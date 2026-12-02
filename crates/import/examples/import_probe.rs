//! A command-line check of the importer, used by CI on Windows:
//!
//! - `import_probe list` finds every browser profile and prints how much
//!   of each it can read (counts only, never passwords or cookie values).
//! - `import_probe stage <pending file> <origin> <page url>` queues a test
//!   sign-in for RBz to save into WebView2 when it next starts.
//! - `import_probe saved <WebView2 user data folder>` prints the sign-ins
//!   saved there (sites and user names).

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("list") => list(),
        #[cfg(windows)]
        Some("stage") if args.len() == 4 => {
            let login = rbz_import::Login {
                origin: args[2].clone(),
                url: args[3].clone(),
                action: String::new(),
                username_field: "email".into(),
                password_field: "password".into(),
                username: "ci@example.com".into(),
                password: "ci-password-123".into(),
                created: 0,
            };
            let n = rbz_import::webview2::stage_logins(args[1].as_ref(), &[login]).expect("stage");
            println!("staged; {n} waiting");
        }
        #[cfg(windows)]
        Some("saved") if args.len() == 2 => {
            match rbz_import::webview2::saved_logins(args[1].as_ref()) {
                Ok(logins) => {
                    println!("{} saved sign-ins", logins.len());
                    for l in logins {
                        println!(
                            "  {} as {} ({} chars)",
                            l.origin,
                            l.username,
                            l.password.len()
                        );
                    }
                }
                Err(err) => {
                    println!("error: {err}");
                    std::process::exit(1);
                }
            }
        }
        _ => {
            eprintln!("usage: import_probe list | stage <file> <origin> <url> | saved <dir>");
            std::process::exit(2);
        }
    }
}

fn list() {
    let profiles = rbz_import::find_profiles();
    println!("{} profiles found", profiles.len());
    for profile in &profiles {
        let started = std::time::Instant::now();
        let got = rbz_import::import(profile, rbz_import::Choice::ALL, "");
        println!(
            "{} [{}]: {} visits, {} bookmarks, {} passwords, {} cookies ({} ms)",
            profile.label(),
            profile.dir.display(),
            got.history.len(),
            got.bookmarks.len(),
            got.logins.len(),
            got.cookies.len(),
            started.elapsed().as_millis()
        );
        if let Some(v) = got.history.first() {
            println!("  newest visit: {} {}", v.time, v.url);
        }
        for problem in &got.problems {
            println!("  problem: {problem}");
        }
    }
}
