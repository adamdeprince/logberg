use std::{
    env,
    io::Write,
    path::Path,
    process::{Command, Stdio},
};

use anyhow::{Context, Result, ensure};
use url::Url;

pub fn address(value: &str) -> Option<String> {
    let value = value.trim();
    let (local, domain) = value.split_once('@')?;
    // SMTP mailbox limits and unquoted dot-atom syntax.
    let atext = |byte: u8| byte.is_ascii_alphanumeric() || b"!#$%&'*+-/=?^_`{|}~".contains(&byte);
    (value.len() <= 254
        && local.len() <= 64
        && local
            .split('.')
            .all(|part| !part.is_empty() && part.bytes().all(atext))
        && domain.contains('.')
        && domain.split('.').all(|part| {
            !part.is_empty()
                && part.len() <= 63
                && !part.starts_with('-')
                && !part.ends_with('-')
                && part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        }))
    .then(|| value.to_ascii_lowercase())
}

pub fn available() -> bool {
    env::var("MUNI_MAIL_FROM")
        .ok()
        .as_deref()
        .and_then(address)
        .is_some()
}

pub fn send(to: &str, subject: &str, body: &str) -> Result<()> {
    let from = env::var("MUNI_MAIL_FROM")
        .ok()
        .as_deref()
        .and_then(address)
        .context("Configure MUNI_MAIL_FROM for citizen email")?;
    let to = address(to).context("Invalid email recipient")?;
    let message = message(&from, &to, subject, body);
    match env::var("MUNI_SMTP_URL") {
        Ok(url) => smtp(&url, &from, &to, &message),
        Err(env::VarError::NotPresent) => {
            let program =
                env::var_os("MUNI_SENDMAIL").unwrap_or_else(|| "/usr/sbin/sendmail".into());
            sendmail(Path::new(&program), &from, &to, &message)
        }
        Err(error) => Err(error.into()),
    }
}

fn message(from: &str, to: &str, subject: &str, body: &str) -> String {
    format!(
        "From: <{from}>\r\nTo: <{to}>\r\nSubject: {subject}\r\nDate: {}\r\nMessage-ID: <{}@{}>\r\nMIME-Version: 1.0\r\nContent-Type: text/plain; charset=UTF-8\r\n\r\n{}\r\n",
        chrono::Utc::now().to_rfc2822(),
        uuid::Uuid::new_v4(),
        from.split_once('@').unwrap().1,
        body.replace('\n', "\r\n")
    )
}

fn sendmail(program: &Path, from: &str, to: &str, message: &str) -> Result<()> {
    let mut child = Command::new(program)
        .args(["-i", "-f", from, "--", to])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("Start the local SMTP mail transfer agent")?;
    let written = child
        .stdin
        .take()
        .context("Open sendmail input")?
        .write_all(message.as_bytes());
    let status = child.wait()?;
    written?;
    ensure!(
        status.success(),
        "Local mail transfer agent rejected the message"
    );
    Ok(())
}

fn smtp(value: &str, from: &str, to: &str, message: &str) -> Result<()> {
    let url = Url::parse(value).context("Invalid MUNI_SMTP_URL")?;
    ensure!(
        matches!(url.scheme(), "smtp" | "smtps")
            && url.host_str().is_some()
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none()
            && matches!(url.path(), "" | "/"),
        "Use an SMTP server URL without credentials"
    );
    let local = url
        .host_str()
        .is_some_and(|host| matches!(host, "localhost" | "127.0.0.1" | "[::1]"));
    let user = env::var("MUNI_SMTP_USER").ok();
    let password = env::var("MUNI_SMTP_PASSWORD").ok();
    ensure!(
        user.is_some() == password.is_some(),
        "Configure both SMTP credentials"
    );
    let mut file = tempfile::NamedTempFile::new()?;
    file.write_all(message.as_bytes())?;
    file.flush()?;
    let mut command = Command::new("curl");
    command
        .args([
            "--disable",
            "--silent",
            "--show-error",
            "--max-time",
            "30",
            "--noproxy",
            "*",
            "--url",
            value,
            "--mail-from",
            from,
            "--mail-rcpt",
            to,
            "--upload-file",
        ])
        .arg(file.path())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if !local || user.is_some() {
        command.arg("--ssl-reqd");
    }
    let status = if let (Some(user), Some(password)) = (user, password) {
        let credentials = format!("{user}:{password}");
        ensure!(
            !user.contains(':') && !credentials.chars().any(char::is_control),
            "Invalid SMTP credentials"
        );
        let escaped = credentials.replace('\\', "\\\\").replace('"', "\\\"");
        let mut child = command
            .args(["--config", "-"])
            .stdin(Stdio::piped())
            .spawn()
            .context("Start curl SMTP")?;
        let written = writeln!(
            child.stdin.take().context("Open curl config input")?,
            "user = \"{escaped}\""
        );
        let status = child.wait()?;
        written?;
        status
    } else {
        command
            .stdin(Stdio::null())
            .status()
            .context("Start curl SMTP")?
    };
    ensure!(status.success(), "SMTP delivery failed ({status})");
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use std::{fs, os::unix::fs::PermissionsExt};

    use super::*;

    #[test]
    fn mail_transfer_agent_receives_a_recovery_link() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let program = dir.path().join("sendmail");
        fs::write(
            &program,
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"${0%/*}/envelope\"\ncat > \"${0%/*}/message.eml\"\n",
        )?;
        fs::set_permissions(&program, fs::Permissions::from_mode(0o700))?;
        let from = "no-reply@example.test";
        let to = "reader@example.test";
        let url = "https://example.test/account/email/id/secret";
        let email = message(
            from,
            to,
            "Reset your citizen account password",
            &format!("Follow this link\n\n{url}"),
        );
        sendmail(&program, from, to, &email)?;
        assert_eq!(
            fs::read_to_string(dir.path().join("envelope"))?,
            format!("-i\n-f\n{from}\n--\n{to}\n")
        );
        assert_eq!(fs::read_to_string(dir.path().join("message.eml"))?, email);
        assert!(email.contains(&format!("\r\n\r\nFollow this link\r\n\r\n{url}\r\n")));
        assert!(address("reader@example.test\nBcc: victim@example.test").is_none());
        Ok(())
    }
}
