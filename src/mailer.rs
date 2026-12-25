//! Mails through the configured provider (`EMAIL_PROVIDER`).

use std::time::Duration;

use tracing::{error, info, warn};

use crate::config::{EmailProvider, EmailSettings};
use crate::error::{AppError, AppResult};

/// How long a notice may take, on its own task.
const NOTICE_TIMEOUT: Duration = Duration::from_secs(30);

/// Send one mail. Without a provider (`console`) nothing is sent.
pub async fn send(
    settings: &EmailSettings,
    to: &str,
    subject: &str,
    text: &str,
    html: &str,
) -> AppResult<()> {
    match settings.provider {
        EmailProvider::Console => Ok(()),
        EmailProvider::Resend => send_via_resend(settings, to, subject, text, html).await,
        EmailProvider::Sendgrid => send_via_sendgrid(settings, to, subject, text, html).await,
        EmailProvider::Postmark => send_via_postmark(settings, to, subject, text, html).await,
        EmailProvider::Smtp => send_via_smtp(settings, to, subject, text, html).await,
    }
}

/// Tell somebody what has happened, in a few paragraphs of plain text. Whatever it is
/// about neither waits for the mail nor fails with it.
pub fn notify(settings: &EmailSettings, to: &str, subject: &'static str, paragraphs: Vec<String>) {
    if matches!(settings.provider, EmailProvider::Console) {
        return;
    }
    let (settings, to) = (settings.clone(), to.to_string());
    tokio::spawn(async move {
        let (text, html) = notice(&paragraphs);
        let sent =
            tokio::time::timeout(NOTICE_TIMEOUT, send(&settings, &to, subject, &text, &html));
        match sent.await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => warn!(error = %e, subject, "A notice was not sent"),
            Err(_) => warn!(subject, "A notice was not sent in time"),
        }
    });
}

/// The two bodies of a notice.
fn notice(paragraphs: &[String]) -> (String, String) {
    let text = format!(
        "Hi,\n\n{}\n\nBest,\nThe Spooled Cloud Team",
        paragraphs.join("\n\n")
    );
    let body: String = paragraphs
        .iter()
        .map(|p| format!("    <p>{}</p>\n", escape(p)))
        .collect();
    let html = format!(
        r#"<!DOCTYPE html>
<html>
<head><meta charset="UTF-8"></head>
<body style="font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', Roboto, sans-serif; max-width: 600px; margin: 0 auto; padding: 20px;">
    <div style="text-align: center; margin-bottom: 30px;">
        <h1 style="color: #10b981; margin: 0;">Spooled Cloud</h1>
    </div>
    <p>Hi,</p>
{body}    <hr style="border: none; border-top: 1px solid #e5e7eb; margin: 30px 0;">
    <p style="color: #9ca3af; font-size: 12px; text-align: center;">
        Spooled Cloud - Distributed Job Queue
    </p>
</body>
</html>"#
    );
    (text, html)
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// Where the provider takes mails.
fn api_url<'a>(settings: &'a EmailSettings, provider: &'a str) -> &'a str {
    settings.api_url.as_deref().unwrap_or(provider)
}

/// Send email via Resend
async fn send_via_resend(
    settings: &EmailSettings,
    to: &str,
    subject: &str,
    text: &str,
    html: &str,
) -> AppResult<()> {
    let api_key = settings
        .api_key
        .as_ref()
        .ok_or_else(|| AppError::Internal("EMAIL_API_KEY not configured for Resend".to_string()))?;

    let client = reqwest::Client::new();
    let response = client
        .post(api_url(settings, "https://api.resend.com/emails"))
        .header("Authorization", format!("Bearer {}", api_key))
        .json(&serde_json::json!({
            "from": format!("{} <{}>", settings.from_name, settings.from_address),
            "to": [to],
            "subject": subject,
            "text": text,
            "html": html
        }))
        .send()
        .await
        .map_err(|e| AppError::Internal(format!("Failed to send email: {}", e)))?;

    if !response.status().is_success() {
        let error = response.text().await.unwrap_or_default();
        error!(error = %error, "Resend email failed");
        return Err(AppError::Internal("Failed to send email".to_string()));
    }

    Ok(())
}

/// Send email via SendGrid
async fn send_via_sendgrid(
    settings: &EmailSettings,
    to: &str,
    subject: &str,
    text: &str,
    html: &str,
) -> AppResult<()> {
    let api_key = settings.api_key.as_ref().ok_or_else(|| {
        AppError::Internal("EMAIL_API_KEY not configured for SendGrid".to_string())
    })?;

    let client = reqwest::Client::new();
    let response = client
        .post(api_url(settings, "https://api.sendgrid.com/v3/mail/send"))
        .header("Authorization", format!("Bearer {}", api_key))
        .json(&serde_json::json!({
            "personalizations": [{
                "to": [{"email": to}]
            }],
            "from": {
                "email": settings.from_address,
                "name": settings.from_name
            },
            "subject": subject,
            "content": [
                {"type": "text/plain", "value": text},
                {"type": "text/html", "value": html}
            ]
        }))
        .send()
        .await
        .map_err(|e| AppError::Internal(format!("Failed to send email: {}", e)))?;

    if !response.status().is_success() {
        let error = response.text().await.unwrap_or_default();
        error!(error = %error, "SendGrid email failed");
        return Err(AppError::Internal("Failed to send email".to_string()));
    }

    Ok(())
}

/// Send email via Postmark
async fn send_via_postmark(
    settings: &EmailSettings,
    to: &str,
    subject: &str,
    text: &str,
    html: &str,
) -> AppResult<()> {
    let api_key = settings.api_key.as_ref().ok_or_else(|| {
        AppError::Internal("EMAIL_API_KEY not configured for Postmark".to_string())
    })?;

    let client = reqwest::Client::new();
    let response = client
        .post(api_url(settings, "https://api.postmarkapp.com/email"))
        .header("X-Postmark-Server-Token", api_key)
        .header("Accept", "application/json")
        .json(&serde_json::json!({
            "From": format!("{} <{}>", settings.from_name, settings.from_address),
            "To": to,
            "Subject": subject,
            "TextBody": text,
            "HtmlBody": html
        }))
        .send()
        .await
        .map_err(|e| AppError::Internal(format!("Failed to send email: {}", e)))?;

    if !response.status().is_success() {
        let error = response.text().await.unwrap_or_default();
        error!(error = %error, "Postmark email failed");
        return Err(AppError::Internal("Failed to send email".to_string()));
    }

    Ok(())
}

/// Send email via SMTP (using lettre)
async fn send_via_smtp(
    settings: &EmailSettings,
    to: &str,
    subject: &str,
    text: &str,
    html: &str,
) -> AppResult<()> {
    use lettre::{
        message::{header::ContentType, Mailbox, MultiPart, SinglePart},
        transport::smtp::authentication::Credentials,
        AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor,
    };

    let smtp_host = settings
        .smtp_host
        .as_ref()
        .ok_or_else(|| AppError::Internal("SMTP_HOST not configured".to_string()))?;

    let smtp_port = settings.smtp_port.unwrap_or(587);

    let from_mailbox: Mailbox = format!("{} <{}>", settings.from_name, settings.from_address)
        .parse()
        .map_err(|e| AppError::Internal(format!("Invalid from address: {}", e)))?;

    let to_mailbox: Mailbox = to
        .parse()
        .map_err(|e| AppError::Internal(format!("Invalid to address: {}", e)))?;

    let email = Message::builder()
        .from(from_mailbox)
        .to(to_mailbox)
        .subject(subject)
        .multipart(
            MultiPart::alternative()
                .singlepart(
                    SinglePart::builder()
                        .header(ContentType::TEXT_PLAIN)
                        .body(text.to_string()),
                )
                .singlepart(
                    SinglePart::builder()
                        .header(ContentType::TEXT_HTML)
                        .body(html.to_string()),
                ),
        )
        .map_err(|e| AppError::Internal(format!("Failed to build email: {}", e)))?;

    // Build SMTP transport
    let transport = if let (Some(username), Some(password)) = (
        settings.smtp_username.as_ref(),
        settings.smtp_password.as_ref(),
    ) {
        let creds = Credentials::new(username.clone(), password.clone());
        AsyncSmtpTransport::<Tokio1Executor>::starttls_relay(smtp_host)
            .map_err(|e| AppError::Internal(format!("Failed to create SMTP transport: {}", e)))?
            .port(smtp_port)
            .credentials(creds)
            .build()
    } else {
        // No auth
        AsyncSmtpTransport::<Tokio1Executor>::starttls_relay(smtp_host)
            .map_err(|e| AppError::Internal(format!("Failed to create SMTP transport: {}", e)))?
            .port(smtp_port)
            .build()
    };

    transport
        .send(email)
        .await
        .map_err(|e| AppError::Internal(format!("Failed to send email via SMTP: {}", e)))?;

    info!(to = %to, "Email sent via SMTP");

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_notice_shows_names_as_text() {
        let (text, html) = notice(&["The webhook \"<b>x</b>\" is off.".to_string()]);
        assert!(text.contains("\"<b>x</b>\""), "{text}");
        assert!(html.contains("&quot;&lt;b&gt;x&lt;/b&gt;&quot;"), "{html}");
        assert!(!html.contains("<b>x"), "{html}");
    }
}
