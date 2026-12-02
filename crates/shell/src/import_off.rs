//! Stands in for `import.rs` in builds without the `importer` feature:
//! no importing from other browsers, and no code that reads their
//! passwords or cookies.

use iced::{Element, Task};

use crate::{Browser, Message};

/// This build can't import from other browsers.
pub const AVAILABLE: bool = false;

#[derive(Debug, Clone)]
pub enum Msg {
    Open,
}

#[derive(Debug)]
pub struct Panel;

pub fn apply_pending_logins() {}

impl Browser {
    pub(crate) fn import_update(&mut self, _msg: Msg) -> Task<Message> {
        Task::none()
    }

    pub(crate) fn import_view<'a>(&'a self, _panel: &'a Panel) -> Element<'a, Message> {
        iced::widget::column![].into()
    }
}
