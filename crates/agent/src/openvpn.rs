//! Интерактивный management-адаптер OpenVPN (в том числе Pritunl).
//!
//! Реализованы обычный `auth-user-pass`, статический `SCRV1`, динамический
//! `CRV1` и `CR_TEXT` по официальному `doc/management-notes.txt` OpenVPN.
//! Management socket — Unix-сокет в tmpfs-каталоге бутылки с правами 0700;
//! секреты передаются только через этот канал, никогда через argv.

#![cfg_attr(not(any(unix, test)), allow(dead_code))]

use std::path::{Path, PathBuf};
use std::sync::Arc;
#[cfg(unix)]
use std::time::Duration;

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine as _;
#[cfg(unix)]
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio_util::sync::CancellationToken;

use crate::otp::OtpBroker;

/// Динамический challenge, который применяется к следующему запросу Auth.
#[derive(Debug, Clone, PartialEq, Eq)]
struct DynamicChallenge {
    state_id: String,
    username: Option<String>,
    prompt: String,
}

/// Разобранное уведомление management interface.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ManagementEvent {
    NeedAuth {
        static_challenge: Option<(u8, String)>,
    },
    Dynamic(DynamicChallenge),
    CrText(String),
    Other,
}

fn parse_management_line(line: &str) -> ManagementEvent {
    if line.starts_with(">PASSWORD:Need 'Auth' username/password") {
        let static_challenge = line.split_once(" SC:").and_then(|(_, challenge)| {
            let (flags, prompt) = challenge.split_once(',')?;
            Some((flags.parse::<u8>().ok()?, prompt.to_string()))
        });
        return ManagementEvent::NeedAuth { static_challenge };
    }
    if line.starts_with(">PASSWORD:Verification Failed:") {
        if let Some(start) = line.find("['CRV1:") {
            let encoded = &line[start + 2..];
            let encoded = encoded.strip_suffix("']").unwrap_or(encoded);
            let mut parts = encoded.splitn(5, ':');
            if let (Some("CRV1"), Some(_flags), Some(state), Some(user64), Some(prompt)) = (
                parts.next(),
                parts.next(),
                parts.next(),
                parts.next(),
                parts.next(),
            ) {
                return ManagementEvent::Dynamic(DynamicChallenge {
                    state_id: state.to_string(),
                    username: BASE64
                        .decode(user64)
                        .ok()
                        .and_then(|bytes| String::from_utf8(bytes).ok()),
                    prompt: prompt.to_string(),
                });
            }
        }
    }
    for prefix in [">INFOMSG:CR_TEXT:", ">INFO:CR_TEXT:"] {
        if let Some(challenge) = line.strip_prefix(prefix) {
            let mut parts = challenge.splitn(2, ':');
            let _flags = parts.next();
            if let Some(prompt) = parts.next() {
                return ManagementEvent::CrText(prompt.to_string());
            }
        }
    }
    ManagementEvent::Other
}

fn quote(value: &str) -> String {
    format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
}

fn auth_commands(
    username: &str,
    password: &str,
    static_challenge: Option<(u8, &str)>,
    dynamic: Option<&DynamicChallenge>,
    response: Option<&str>,
) -> String {
    let (username, password) = if let Some(dynamic) = dynamic {
        (
            dynamic.username.as_deref().unwrap_or(username),
            format!(
                "CRV1::{}::{}",
                dynamic.state_id,
                response.unwrap_or_default()
            ),
        )
    } else if let Some((flags, _)) = static_challenge {
        let response = response.unwrap_or_default();
        let password = if flags & 0x2 != 0 {
            format!("{password}{response}")
        } else {
            format!(
                "SCRV1:{}:{}",
                BASE64.encode(password.as_bytes()),
                BASE64.encode(response.as_bytes())
            )
        };
        (username, password)
    } else {
        (username, password.to_string())
    };
    format!(
        "username \"Auth\" {}\npassword \"Auth\" {}\n",
        quote(username),
        quote(&password)
    )
}

/// Слушает management socket до остановки бутылки. Работает и после Ready,
/// поэтому повторная аутентификация OpenVPN создаёт новый challenge.
#[cfg(unix)]
pub async fn run_management(
    socket_path: PathBuf,
    username: String,
    password: String,
    broker: Arc<OtpBroker>,
    cancel: CancellationToken,
) {
    use tokio::net::UnixStream;

    let stream = loop {
        tokio::select! {
            () = cancel.cancelled() => return,
            result = UnixStream::connect(&socket_path) => match result {
                Ok(stream) => break stream,
                Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
            }
        }
    };
    let (read, mut write) = stream.into_split();
    let mut lines = BufReader::new(read).lines();
    let mut dynamic: Option<DynamicChallenge> = None;

    loop {
        let line = tokio::select! {
            () = cancel.cancelled() => return,
            line = lines.next_line() => match line {
                Ok(Some(line)) => line,
                Ok(None) => return,
                Err(error) => {
                    tracing::warn!(%error, "ошибка чтения management socket OpenVPN");
                    return;
                }
            }
        };
        match parse_management_line(&line) {
            ManagementEvent::Dynamic(challenge) => dynamic = Some(challenge),
            ManagementEvent::NeedAuth { static_challenge } => {
                let dynamic_challenge = dynamic.take();
                let needs_response = static_challenge.is_some() || dynamic_challenge.is_some();
                let response = if needs_response {
                    let prompt = dynamic_challenge
                        .as_ref()
                        .map(|challenge| challenge.prompt.clone())
                        .or_else(|| static_challenge.as_ref().map(|(_, prompt)| prompt.clone()))
                        .unwrap_or_else(|| "Введите одноразовый код".to_string());
                    match wait_response(&broker, prompt, &cancel).await {
                        Some(code) => Some(code),
                        None => return,
                    }
                } else {
                    None
                };
                let commands = auth_commands(
                    &username,
                    &password,
                    static_challenge
                        .as_ref()
                        .map(|(flags, prompt)| (*flags, prompt.as_str())),
                    dynamic_challenge.as_ref(),
                    response.as_deref(),
                );
                if let Err(error) = write.write_all(commands.as_bytes()).await {
                    tracing::warn!(%error, "не удалось передать ответ OpenVPN");
                    return;
                }
            }
            ManagementEvent::CrText(prompt) => {
                let Some(response) = wait_response(&broker, prompt, &cancel).await else {
                    return;
                };
                let command = format!("cr-response {}\n", BASE64.encode(response.as_bytes()));
                if let Err(error) = write.write_all(command.as_bytes()).await {
                    tracing::warn!(%error, "не удалось передать CR_TEXT-ответ OpenVPN");
                    return;
                }
            }
            ManagementEvent::Other => {}
        }
    }
}

#[cfg(unix)]
async fn wait_response(
    broker: &OtpBroker,
    prompt: String,
    cancel: &CancellationToken,
) -> Option<String> {
    let (_challenge, response) = broker.request(prompt).ok()?;
    tokio::select! {
        () = cancel.cancelled() => None,
        response = response => response.ok().flatten().map(|code| code.expose().to_string()),
    }
}

#[cfg(not(unix))]
pub async fn run_management(
    _socket_path: PathBuf,
    _username: String,
    _password: String,
    _broker: Arc<OtpBroker>,
    _cancel: CancellationToken,
) {
}

/// Определяет путь сокета до записи рабочего конфига.
pub fn management_socket(run_dir: &Path) -> PathBuf {
    run_dir.join("management.sock")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_static_dynamic_and_cr_text_challenges() {
        assert_eq!(
            parse_management_line(
                ">PASSWORD:Need 'Auth' username/password SC:1,Please enter token PIN"
            ),
            ManagementEvent::NeedAuth {
                static_challenge: Some((1, "Please enter token PIN".into()))
            }
        );
        let ManagementEvent::Dynamic(dynamic) = parse_management_line(
            ">PASSWORD:Verification Failed: 'Auth' ['CRV1:R,E:state-id:Y3Ix:Please enter token PIN']",
        ) else {
            panic!("динамический challenge не распознан");
        };
        assert_eq!(dynamic.state_id, "state-id");
        assert_eq!(dynamic.username.as_deref(), Some("cr1"));
        assert_eq!(dynamic.prompt, "Please enter token PIN");
        assert_eq!(
            parse_management_line(">INFOMSG:CR_TEXT:R:Введите код из приложения"),
            ManagementEvent::CrText("Введите код из приложения".into())
        );
    }

    #[test]
    fn ordinary_auth_is_escaped_without_otp() {
        let commands = auth_commands("user\\name", "p\"ass", None, None, None);
        assert_eq!(
            commands,
            "username \"Auth\" \"user\\\\name\"\npassword \"Auth\" \"p\\\"ass\"\n"
        );
    }

    #[test]
    fn static_challenge_uses_scrv1_base64_or_concatenation() {
        assert!(
            auth_commands("user", "bar", Some((1, "PIN")), None, Some("8675309"))
                .contains("SCRV1:YmFy:ODY3NTMwOQ==")
        );
        assert!(
            auth_commands("user", "bar", Some((3, "PIN")), None, Some("8675309"))
                .contains("\"bar8675309\"")
        );
    }

    #[test]
    fn dynamic_challenge_uses_official_crv1_shape() {
        let challenge = DynamicChallenge {
            state_id: "state".into(),
            username: Some("cr1".into()),
            prompt: "PIN".into(),
        };
        let commands = auth_commands("ignored", "secret", None, Some(&challenge), Some("123456"));
        assert!(commands.contains("username \"Auth\" \"cr1\""));
        assert!(commands.contains("password \"Auth\" \"CRV1::state::123456\""));
        assert!(!commands.contains("secret"));
    }

    #[test]
    fn ignored_messages_do_not_create_challenges() {
        for line in [
            ">STATE:123,CONNECTED,SUCCESS,10.0.0.2,,,,",
            ">PASSWORD:Need 'Private Key' password",
            ">PASSWORD:Auth-Token:secret-token",
        ] {
            assert_eq!(parse_management_line(line), ManagementEvent::Other);
        }
    }
}
