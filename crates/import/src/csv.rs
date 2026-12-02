//! Password CSV files, as exported by Chrome, Edge, Opera, Brave, Firefox
//! and most password managers. This is the way to bring over passwords a
//! browser won't share directly (Chrome's app-bound encryption).

use std::path::Path;

use crate::{Login, is_web};

/// Reads the sign-ins in a password CSV file.
pub fn read_password_csv(path: &Path) -> Result<Vec<Login>, String> {
    let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
    let text = String::from_utf8_lossy(&bytes);
    parse(text.trim_start_matches('\u{feff}'))
}

fn parse(text: &str) -> Result<Vec<Login>, String> {
    let mut rows = records(text).into_iter();
    let header: Vec<String> = rows
        .next()
        .ok_or("The file is empty.")?
        .into_iter()
        .map(|h| h.trim().to_ascii_lowercase())
        .collect();
    let find = |names: &[&str]| header.iter().position(|h| names.contains(&h.as_str()));
    let (Some(url), Some(user), Some(pass)) = (
        find(&["url", "website", "login_uri", "web site", "origin"]),
        find(&["username", "login_username", "user", "login", "user name"]),
        find(&["password", "login_password"]),
    ) else {
        return Err(
            "This doesn't look like a password file (it needs url, username and password columns)."
                .into(),
        );
    };
    let action = find(&["formactionorigin"]);
    let mut out = Vec::new();
    for row in rows {
        let cell = |i: usize| row.get(i).map(|s| s.trim().to_string()).unwrap_or_default();
        let page = cell(url);
        let Some(origin) = crate::origin_of(&page).filter(|_| is_web(&page)) else {
            continue;
        };
        let password = cell(pass);
        if password.is_empty() {
            continue;
        }
        out.push(Login {
            url: page,
            action: action.map(cell).unwrap_or_default(),
            username_field: String::new(),
            password_field: String::new(),
            origin,
            username: cell(user),
            password,
            created: 0,
        });
    }
    Ok(out)
}

/// Splits CSV text into records, handling quoted fields with commas,
/// doubled quotes and line breaks.
fn records(text: &str) -> Vec<Vec<String>> {
    let mut rows = Vec::new();
    let mut row = Vec::new();
    let mut field = String::new();
    let mut quoted = false;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if quoted {
            match c {
                '"' if chars.peek() == Some(&'"') => {
                    field.push('"');
                    chars.next();
                }
                '"' => quoted = false,
                _ => field.push(c),
            }
            continue;
        }
        match c {
            '"' => quoted = true,
            ',' => row.push(std::mem::take(&mut field)),
            '\r' => {}
            '\n' => {
                row.push(std::mem::take(&mut field));
                if row.iter().any(|f| !f.is_empty()) {
                    rows.push(std::mem::take(&mut row));
                } else {
                    row.clear();
                }
            }
            _ => field.push(c),
        }
    }
    row.push(field);
    if row.iter().any(|f| !f.is_empty()) {
        rows.push(row);
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_chrome_export() {
        let text = "name,url,username,password,note\r\n\
                    github.com,https://github.com/login,anna,\"p,a\"\"ss\",\r\n\
                    app,android://abc@com.example/,x,y,\r\n\
                    empty,https://e.example/,x,,\r\n";
        let logins = parse(text).unwrap();
        assert_eq!(logins.len(), 1);
        assert_eq!(logins[0].origin, "https://github.com");
        assert_eq!(logins[0].url, "https://github.com/login");
        assert_eq!(logins[0].password, "p,a\"ss");
    }

    #[test]
    fn reads_firefox_export() {
        let text = "\"url\",\"username\",\"password\",\"httpRealm\",\"formActionOrigin\",\"guid\",\"timeCreated\",\"timeLastUsed\",\"timePasswordChanged\"\n\
                    \"https://www.reddit.com\",\"anna\",\"multi\nline\",,\"https://www.reddit.com\",\"{x}\",\"1\",\"1\",\"1\"\n";
        let logins = parse(text).unwrap();
        assert_eq!(logins.len(), 1);
        assert_eq!(logins[0].password, "multi\nline");
        assert_eq!(logins[0].action, "https://www.reddit.com");
    }

    #[test]
    fn rejects_other_csv() {
        assert!(parse("a,b\n1,2\n").is_err());
    }
}
