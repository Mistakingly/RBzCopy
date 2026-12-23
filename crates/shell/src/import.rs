//! Settings › "Import from another browser": brings history, bookmarks,
//! saved passwords and cookies (sign-ins) over from Chrome, Edge, Opera,
//! Brave, Vivaldi, Firefox, Zen and other Firefox-based browsers.
//!
//! The reading is done by the `rbz-import` crate; this module is the panel
//! and the glue that stores what it read in RBz's own history, bookmarks,
//! cookie jar and (on Windows) WebView2's password manager.

use std::sync::Arc;

use iced::widget::text::Wrapping;
use iced::widget::{button, column, container, text, text_input};
use iced::{Element, Length, Task};
use rbz_import::{Choice, Imported, Login, Profile};

use crate::{Browser, DIM_TEXT, Message, address_style, pin_style, tab_style};

const ONLINE: iced::Color = iced::Color::from_rgb(0.35, 0.8, 0.5);
const WARN: iced::Color = iced::Color::from_rgb(0.9, 0.65, 0.3);

/// Passwords waiting to be saved into WebView2's password manager, which
/// only happens while no webview runs (see [`apply_pending_logins`]).
#[cfg_attr(not(windows), allow(dead_code))]
const PENDING_LOGINS: &str = "pending-logins.bin";

/// This build can import from other browsers.
pub const AVAILABLE: bool = true;

#[derive(Debug, Clone)]
pub enum Msg {
    Open,
    Back,
    Select(usize),
    SetHistory(bool),
    SetBookmarks(bool),
    SetPasswords(bool),
    SetCookies(bool),
    PrimaryPassword(String),
    Start,
    Done(Arc<Imported>),
    PickCsv,
    CsvDone(Option<Result<Vec<Login>, String>>),
    Restart,
}

#[derive(Debug)]
pub struct Panel {
    profiles: Vec<Profile>,
    selected: usize,
    choice: Choice,
    primary_password: String,
    needs_primary_password: bool,
    busy: bool,
    /// What the last import did: (line, is it a problem).
    report: Vec<(String, bool)>,
    /// Passwords imported this session that wait for a restart.
    pending: usize,
}

impl Panel {
    fn new() -> Self {
        Self {
            profiles: rbz_import::find_profiles(),
            selected: 0,
            choice: Choice::ALL,
            primary_password: String::new(),
            needs_primary_password: false,
            busy: false,
            report: Vec::new(),
            pending: 0,
        }
    }
}

/// Saves passwords imported last time into WebView2's password manager.
/// Call before the first webview is created.
pub fn apply_pending_logins() {
    #[cfg(windows)]
    {
        let (Some(config), Some(profile)) = (crate::config_dir(), rbz_engine::webview2_user_data())
        else {
            return;
        };
        match rbz_import::webview2::apply_pending(&config.join(PENDING_LOGINS), &profile) {
            Ok(0) => {}
            Ok(n) => eprintln!("rbz: saved {n} imported passwords"),
            Err(err) => eprintln!("rbz: imported passwords not saved yet: {err}"),
        }
    }
}

fn plural(n: usize, one: &str, many: &str) -> String {
    let word = if n == 1 { one } else { many };
    // 1234 -> "1,234"
    let digits = n.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    format!("{out} {word}")
}

impl Browser {
    pub(crate) fn import_update(&mut self, msg: Msg) -> Task<Message> {
        if let Msg::Open = msg {
            self.import = Some(Panel::new());
            return Task::none();
        }
        let Some(panel) = self.import.as_mut() else {
            return Task::none();
        };
        match msg {
            Msg::Open => {}
            Msg::Back => self.import = None,
            Msg::Select(i) => {
                if !panel.busy && i < panel.profiles.len() {
                    panel.selected = i;
                    panel.needs_primary_password = false;
                    panel.primary_password.clear();
                }
            }
            Msg::SetHistory(on) => panel.choice.history = on,
            Msg::SetBookmarks(on) => panel.choice.bookmarks = on,
            Msg::SetPasswords(on) => panel.choice.passwords = on,
            Msg::SetCookies(on) => panel.choice.cookies = on,
            Msg::PrimaryPassword(password) => panel.primary_password = password,
            Msg::Start => {
                let Some(profile) = panel.profiles.get(panel.selected).cloned() else {
                    return Task::none();
                };
                if panel.busy {
                    return Task::none();
                }
                panel.busy = true;
                panel.report.clear();
                let choice = panel.choice;
                let password = panel.primary_password.clone();
                let (tx, rx) = iced::futures::channel::oneshot::channel();
                std::thread::spawn(move || {
                    let _ = tx.send(rbz_import::import(&profile, choice, &password));
                });
                return Task::perform(rx, |result| {
                    let imported = result.unwrap_or_else(|_| Imported {
                        problems: vec!["The import stopped unexpectedly.".into()],
                        ..Imported::default()
                    });
                    Message::Import(Msg::Done(Arc::new(imported)))
                });
            }
            Msg::Done(imported) => {
                let name = panel
                    .profiles
                    .get(panel.selected)
                    .map(Profile::label)
                    .unwrap_or_default();
                let imported = Arc::unwrap_or_clone(imported);
                self.store_import(&name, imported);
            }
            Msg::PickCsv => {
                if panel.busy {
                    return Task::none();
                }
                panel.busy = true;
                let (tx, rx) = iced::futures::channel::oneshot::channel();
                std::thread::spawn(move || {
                    let _ = tx.send(pick_csv());
                });
                return Task::perform(rx, |result| {
                    Message::Import(Msg::CsvDone(result.ok().flatten()))
                });
            }
            Msg::CsvDone(result) => {
                panel.busy = false;
                match result {
                    None => {} // cancelled
                    Some(Err(err)) => panel.report = vec![(err, true)],
                    Some(Ok(logins)) => {
                        panel.report.clear();
                        let imported = Imported {
                            logins,
                            ..Imported::default()
                        };
                        self.store_import("the CSV file", imported);
                    }
                }
            }
            Msg::Restart => {
                self.save_session();
                if let Ok(exe) = std::env::current_exe() {
                    let _ = std::process::Command::new(exe)
                        .arg(crate::instance::RESTART_ARG)
                        .spawn();
                }
                if let Some(id) = self.window {
                    return iced::window::close(id);
                }
                return iced::exit();
            }
        }
        Task::none()
    }

    /// Stores what was read in RBz and writes the report.
    fn store_import(&mut self, source: &str, imported: Imported) {
        let mut done = Vec::new();
        if !imported.history.is_empty() {
            let visits = imported
                .history
                .into_iter()
                .map(|v| crate::history::Entry {
                    time: v.time,
                    url: v.url,
                    title: v.title,
                })
                .collect();
            let n = self.history.import(visits);
            done.push(plural(n, "history visit", "history visits"));
        }
        if !imported.bookmarks.is_empty() {
            let marks = imported
                .bookmarks
                .into_iter()
                .map(|b| crate::bookmarks::Bookmark {
                    url: b.url,
                    title: b.title,
                });
            let n = self.bookmarks.import(marks);
            done.push(plural(n, "bookmark", "bookmarks"));
        }
        let mut problems = imported.problems;
        if !imported.cookies.is_empty() {
            let cookies: Vec<rbz_engine::Cookie> = imported
                .cookies
                .into_iter()
                .map(|c| rbz_engine::Cookie {
                    name: c.name,
                    value: c.value,
                    domain: c.domain,
                    path: c.path,
                    expires: c.expires,
                    secure: c.secure,
                    http_only: c.http_only,
                    same_site: match c.same_site {
                        rbz_import::SameSite::Unspecified => None,
                        rbz_import::SameSite::None => Some(rbz_engine::SameSite::None),
                        rbz_import::SameSite::Lax => Some(rbz_engine::SameSite::Lax),
                        rbz_import::SameSite::Strict => Some(rbz_engine::SameSite::Strict),
                    },
                })
                .collect();
            // Every webview shares one cookie jar, so any of them will do.
            let mut added = None;
            crate::with_toolbar(|engine| added = Some(engine.add_cookies(&cookies)));
            if added.is_none() {
                crate::with_engine(self.active, |engine| {
                    added = Some(engine.add_cookies(&cookies))
                });
            }
            match added {
                Some(n) if n > 0 => done.push(plural(n, "cookie (sign-in)", "cookies (sign-ins)")),
                _ => problems.push("Cookies can't be added on this system yet.".into()),
            }
        }
        #[cfg_attr(not(windows), allow(unused_mut))]
        let mut waiting = 0;
        if !imported.logins.is_empty() {
            #[cfg(windows)]
            match crate::config_dir()
                .ok_or_else(|| "no settings folder".to_string())
                .and_then(|dir| {
                    rbz_import::webview2::stage_logins(&dir.join(PENDING_LOGINS), &imported.logins)
                }) {
                Ok(n) => {
                    waiting = n;
                    done.push(plural(imported.logins.len(), "password", "passwords"));
                }
                Err(err) => problems.push(format!("Passwords could not be kept: {err}")),
            }
            #[cfg(not(windows))]
            problems.push("Saving passwords is only supported on Windows for now.".into());
        }

        let Some(panel) = self.import.as_mut() else {
            return;
        };
        panel.busy = false;
        panel.needs_primary_password = imported.needs_primary_password;
        if waiting > 0 {
            panel.pending = waiting;
        }
        panel.report.clear();
        if done.is_empty() && problems.is_empty() {
            panel
                .report
                .push((format!("Nothing new to import from {source}."), false));
        } else if !done.is_empty() {
            panel.report.push((
                format!("Imported from {source}: {}.", done.join(", ")),
                false,
            ));
        }
        panel.report.extend(problems.into_iter().map(|p| (p, true)));
    }

    /// The import panel, shown in the sidebar in place of Settings.
    pub(crate) fn import_view<'a>(&'a self, panel: &'a Panel) -> Element<'a, Message> {
        let heading = |label| text(label).size(11).color(DIM_TEXT);
        let note = |label: String| text(label).size(11).color(DIM_TEXT);
        let action = |label: &'a str, message: Option<Msg>| {
            button(text(label).size(12))
                .width(Length::Fill)
                .padding([6, 10])
                .on_press_maybe(message.map(Message::Import))
                .style(|_, status| pin_style(false, status))
        };
        let back = button(text("\u{2039} Settings").size(12))
            .padding([4, 8])
            .on_press(Message::Import(Msg::Back))
            .style(|_, status| tab_style(false, status));

        let mut content = column![
            back,
            text("Import from another browser").size(15),
            note(
                "Brings over history, bookmarks, saved passwords and sign-ins. \
                 Nothing changes in the other browser."
                    .into()
            ),
            heading("From"),
        ]
        .spacing(6);

        if panel.profiles.is_empty() {
            content = content.push(note(
                "No other browsers were found (Chrome, Edge, Opera, Brave, Vivaldi, \
                 Firefox, Zen, LibreWolf, Floorp, Waterfox)."
                    .into(),
            ));
        }
        let mut list = column![].spacing(1);
        for (i, profile) in panel.profiles.iter().enumerate() {
            let active = i == panel.selected;
            list = list.push(
                button(
                    container(text(profile.label()).size(13).wrapping(Wrapping::None))
                        .clip(true)
                        .width(Length::Fill),
                )
                .width(Length::Fill)
                .padding([5, 10])
                .on_press(Message::Import(Msg::Select(i)))
                .style(move |_, status| tab_style(active, status)),
            );
        }
        content = content.push(list);

        if !panel.profiles.is_empty() {
            let switch = |label, on: bool, message: fn(bool) -> Msg| {
                iced::widget::toggler(on)
                    .label(label)
                    .text_size(13)
                    .size(16)
                    .spacing(8)
                    .on_toggle(move |on| Message::Import(message(on)))
            };
            let choice = panel.choice;
            content = content.push(heading("What"));
            content = content.push(switch("History", choice.history, Msg::SetHistory));
            content = content.push(switch("Bookmarks", choice.bookmarks, Msg::SetBookmarks));
            content = content.push(switch(
                "Saved passwords",
                choice.passwords,
                Msg::SetPasswords,
            ));
            content = content.push(switch(
                "Cookies (stay signed in)",
                choice.cookies,
                Msg::SetCookies,
            ));
            if panel.needs_primary_password {
                content = content.push(
                    text_input("Primary password", &panel.primary_password)
                        .secure(true)
                        .on_input(|p| Message::Import(Msg::PrimaryPassword(p)))
                        .on_submit(Message::Import(Msg::Start))
                        .padding([6, 10])
                        .size(12)
                        .style(address_style),
                );
            }
            let any = choice.history || choice.bookmarks || choice.passwords || choice.cookies;
            let label = if panel.busy {
                "Importing\u{2026}"
            } else {
                "Import"
            };
            content = content.push(action(label, (any && !panel.busy).then_some(Msg::Start)));
        }

        for (line, problem) in &panel.report {
            let color = if *problem { WARN } else { ONLINE };
            content = content.push(text(line.as_str()).size(11).color(color));
        }

        if cfg!(windows) {
            if panel.pending > 0 {
                content = content.push(note(format!(
                    "{} will be filled in on sign-in pages after RBz restarts.",
                    plural(panel.pending, "password", "passwords")
                )));
                content = content.push(action("Restart RBz now", Some(Msg::Restart)));
            }
            content = content.push(heading("Passwords from a CSV file"));
            content = content.push(note(
                "Chrome locks its passwords to Chrome. In Chrome, open Google Password \
                 Manager \u{203A} Settings \u{203A} Export passwords (Opera, Edge and \
                 Firefox can export too), then pick the file here. Delete the file \
                 afterwards: it isn't encrypted."
                    .into(),
            ));
            content = content.push(action(
                "Import passwords from a CSV file",
                (!panel.busy).then_some(Msg::PickCsv),
            ));
        }

        iced::widget::scrollable(content.spacing(8).padding([4, 6]))
            .height(Length::Fill)
            .into()
    }
}

/// Asks for a password CSV file and reads it. None when cancelled.
fn pick_csv() -> Option<Result<Vec<Login>, String>> {
    #[cfg(windows)]
    {
        let path = rfd::FileDialog::new()
            .set_title("Import passwords from a CSV file")
            .add_filter("Passwords (CSV)", &["csv"])
            .pick_file()?;
        Some(rbz_import::read_password_csv(&path))
    }
    #[cfg(not(windows))]
    None
}
