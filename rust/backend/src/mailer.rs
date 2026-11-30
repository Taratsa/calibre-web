//! Outgoing mail through the configured SMTP server: a port of `cps/tasks/mail.py`'s `send_standard_email` for the one
//! message Rust sends (the registration / password-reset mail of `helper.send_registration_mail`). Settings come from
//! `settings.mail_*` exactly as Flask's `config.get_mail_settings()` holds them: `mail_use_ssl` 0 plain, 1 STARTTLS,
//! 2 implicit TLS (`SMTP_SSL`); a login happens only when `mail_password_e` is set, and that column is Fernet-sealed
//! with the app's `.key` (`secretbox`). The Gmail transport (`mail_server_type` 1) is not supported here: the caller
//! hands that case to Flask.

use crate::authdb;
use lettre::message::Mailbox;
use lettre::transport::smtp::authentication::Credentials;
use lettre::transport::smtp::client::{Tls, TlsParameters};
use lettre::{AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor};
use rusqlite::OptionalExtension;
use std::path::Path;
use std::time::Duration;

/// `settings` columns that decide how a message leaves.
#[derive(Debug, Clone)]
pub struct MailSettings {
    pub server: String,
    pub port: u16,
    pub use_ssl: i64,
    pub login: String,
    pub password: Option<String>,
    pub from: String,
    pub server_type: i64,
}

/// Read the settings; the password is opened with the app's `.key`. `None` when no settings row exists.
pub fn load(app_db: &Path) -> rusqlite::Result<Option<MailSettings>> {
    let conn = authdb::open(app_db)?;
    let row = conn
        .query_row(
            "SELECT mail_server, mail_port, mail_use_ssl, mail_login, mail_password_e, mail_from, mail_server_type
             FROM settings LIMIT 1",
            [],
            |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?.unwrap_or_default(),
                    row.get::<_, Option<i64>>(1)?.unwrap_or(25),
                    row.get::<_, Option<i64>>(2)?.unwrap_or(0),
                    row.get::<_, Option<String>>(3)?.unwrap_or_default(),
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, Option<String>>(5)?.unwrap_or_default(),
                    row.get::<_, Option<i64>>(6)?.unwrap_or(0),
                ))
            },
        )
        .optional()?;
    let Some((server, port, use_ssl, login, sealed, from, server_type)) = row else {
        return Ok(None);
    };
    let password = sealed.filter(|value| !value.is_empty()).and_then(|token| {
        crate::secretbox::SecretBox::from_app_db(app_db).and_then(|sealed| sealed.open(&token))
    });
    Ok(Some(MailSettings {
        server,
        port: u16::try_from(port).unwrap_or(25),
        use_ssl,
        login,
        password,
        from,
        server_type,
    }))
}

/// `helper.send_registration_mail` body, byte for byte (CRLF line ends, no trailing newline).
pub fn registration_text(user_name: &str, password: &str, resend: bool) -> String {
    let mut text = format!("Hi {user_name}!\r\n");
    if !resend {
        text.push_str("Your account at Calibre-Web has been created.\r\n");
    }
    text.push_str("Please log in using the following information:\r\n");
    text.push_str(&format!("Username: {user_name}\r\n"));
    text.push_str(&format!("Password: {password}\r\n"));
    text.push_str("Don't forget to change your password after your first login.\r\n");
    text.push_str("Regards,\r\n\r\n");
    text.push_str("Calibre-Web");
    text
}

/// Send one plain-text message. `Err` is the text Flask's task would record as the failure.
pub async fn send(
    settings: &MailSettings,
    recipient: &str,
    subject: &str,
    text: String,
) -> Result<(), String> {
    if settings.server_type != 0 {
        return Err("the Gmail transport is sent by Flask".to_owned());
    }
    let from: Mailbox = settings
        .from
        .parse()
        .map_err(|error| format!("Error sending e-mail: invalid sender: {error}"))?;
    let to: Mailbox = recipient
        .parse()
        .map_err(|error| format!("Error sending e-mail: invalid recipient: {error}"))?;
    let message = Message::builder()
        .from(from)
        .to(to)
        .subject(subject)
        .body(text)
        .map_err(|error| format!("Error sending e-mail: {error}"))?;
    let tls = || {
        TlsParameters::new(settings.server.clone()).map_err(|error| format!("TLS setup: {error}"))
    };
    let builder = match settings.use_ssl {
        2 => AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous(&settings.server)
            .tls(Tls::Wrapper(tls()?)),
        1 => AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous(&settings.server)
            .tls(Tls::Required(tls()?)),
        _ => AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous(&settings.server),
    };
    let builder = builder
        .port(settings.port)
        .timeout(Some(Duration::from_secs(60)));
    let builder = match &settings.password {
        Some(password) => {
            builder.credentials(Credentials::new(settings.login.clone(), password.clone()))
        }
        None => builder,
    };
    builder
        .build()
        .send(message)
        .await
        .map(|_| ())
        .map_err(|error| format!("Error sending e-mail: {error}"))
}

#[cfg(test)]
mod tests {
    use super::registration_text;

    /// `helper.send_registration_mail`'s `txt`, both branches.
    #[test]
    fn the_registration_text_is_flasks_byte_for_byte() {
        assert_eq!(
            registration_text("hermes", "s3cret!", true),
            "Hi hermes!\r\nPlease log in using the following information:\r\nUsername: hermes\r\nPassword: s3cret!\r\nDon't forget to change your password after your first login.\r\nRegards,\r\n\r\nCalibre-Web"
        );
        assert!(
            registration_text("hermes", "x", false)
                .starts_with("Hi hermes!\r\nYour account at Calibre-Web has been created.\r\n")
        );
    }
}
