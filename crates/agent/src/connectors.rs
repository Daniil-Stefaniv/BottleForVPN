//! Общий жизненный цикл процессных VPN-коннекторов.
//!
//! Каждый коннектор превращает [`UpArgs`] в неизменяемый [`ConnectorSpec`]:
//! самодостаточный конфиг в tmpfs, имя программы, аргументы без паролей и
//! ожидаемый интерфейс. Дальше один runner запускает процесс в namespace,
//! при необходимости передаёт секрет через stdin, ждёт интерфейс и
//! диагностирует ранний выход по sanitized-хвосту журнала.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use bottle_core::profile::TunnelProtocol;
use bottle_core::protocol::UpArgs;

use crate::bottles::{write_pid_file, write_secret_file};
use crate::error::AgentError;
use crate::netns::{run_cmd, run_in_ns, set_mode, NetnsHandle};

const CONNECT_WAIT: Duration = Duration::from_secs(60);
const CONNECT_POLL: Duration = Duration::from_secs(1);

/// Подготовленный запуск одного процессного коннектора.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectorSpec {
    /// Имя для сообщений и журнала.
    pub name: &'static str,
    /// Исполняемый файл внутри appliance.
    pub program: &'static str,
    /// Аргументы; секреты сюда не помещаются.
    pub args: Vec<String>,
    /// Вспомогательная служба, которая должна работать в том же namespace.
    /// Нужна NGate: консольный клиент соединяется с `ngatetun` по локальному сокету.
    pub helper_program: Option<&'static str>,
    /// Публичный сертификат сервера NGate (DER или PEM) из профиля.
    /// Устанавливается в общий `mRoot` NGate-appliance перед запуском клиента.
    pub trusted_root: Option<Vec<u8>>,
    /// Конфиг, записываемый в tmpfs с правами 0600.
    pub config_path: PathBuf,
    pub config: String,
    /// Интерфейс, появление которого означает готовность туннеля.
    /// Пустая строка (NGate) — появление настоящего tunN/tapN.
    pub interface: &'static str,
    /// Секретный stdin (OpenConnect); после записи канал закрывается.
    pub stdin_secret: Option<String>,
    /// Значения, которые нельзя вернуть из журнала в тексте ошибки.
    pub redact: Vec<String>,
}

/// Готовит конфиг и аргументы выбранного открытого коннектора.
///
/// Логин и пароль приходят парой. Для openfortivpn и snx-rs они дописываются
/// в tmpfs-конфиг (0600), для OpenConnect пароль идёт только через stdin.
/// Переводы строк в кредах запрещены: они могли бы добавить новые директивы.
pub fn prepare(args: &UpArgs, run_dir: &Path) -> Result<ConnectorSpec, AgentError> {
    validate_credentials(args)?;
    match args.protocol {
        TunnelProtocol::OpenConnect => prepare_openconnect(args, run_dir),
        TunnelProtocol::Openfortivpn => prepare_openfortivpn(args, run_dir),
        TunnelProtocol::SnxRs => prepare_snx_rs(args, run_dir),
        TunnelProtocol::Ngate => prepare_ngate(args, run_dir),
        TunnelProtocol::WireGuard | TunnelProtocol::OpenVpn => Err(AgentError::InvalidConfig(
            "это не процессный коннектор общего runner".to_string(),
        )),
    }
}

/// Записывает конфиг, запускает коннектор и ждёт его интерфейс.
pub async fn launch(handle: &mut NetnsHandle, spec: ConnectorSpec) -> Result<(), AgentError> {
    write_secret_file(&spec.config_path, &spec.config)?;
    if let Some(certificate) = &spec.trusted_root {
        install_ngate_trusted_root(&spec.config_path, certificate)?;
    }
    let log_path = spec
        .config_path
        .with_file_name(format!("{}.log", spec.name));
    let log_file = std::fs::File::create(&log_path).map_err(|error| {
        AgentError::TunnelFailed(format!("не удалось создать лог {}: {error}", spec.name))
    })?;
    let log_err = log_file.try_clone().map_err(|error| {
        AgentError::TunnelFailed(format!("не удалось открыть лог {}: {error}", spec.name))
    })?;

    let ns = handle.ns_name.clone();
    let mut helper_log_path = None;
    if let Some(helper_program) = spec.helper_program {
        let path = spec
            .config_path
            .with_file_name(format!("{}-service.log", spec.name));
        let log = std::fs::File::create(&path).map_err(|error| {
            AgentError::TunnelFailed(format!(
                "не удалось создать лог службы {}: {error}",
                spec.name
            ))
        })?;
        let log_err = log.try_clone().map_err(|error| {
            AgentError::TunnelFailed(format!(
                "не удалось открыть лог службы {}: {error}",
                spec.name
            ))
        })?;
        let child = Command::new("ip")
            .args(["netns", "exec", &ns, helper_program])
            .stdin(Stdio::null())
            .stdout(log)
            .stderr(log_err)
            .spawn()
            .map_err(|error| {
                AgentError::TunnelFailed(format!(
                    "не удалось запустить службу {}: {error}",
                    spec.name
                ))
            })?;
        let pid = child.id();
        handle.helper_child = Some(child);
        write_pid_file(&spec.config_path.with_file_name("pid-helper"), pid)?;
        helper_log_path = Some(path);

        // Даём локальному сокету службы появиться до запуска клиента.
        tokio::time::sleep(Duration::from_secs(1)).await;
        if let Some(status) = handle
            .helper_child
            .as_mut()
            .and_then(|child| child.try_wait().ok())
            .flatten()
        {
            return Err(AgentError::TunnelFailed(format!(
                "служба {} завершилась ({status}) при запуске{}",
                spec.name,
                helper_log_path
                    .as_deref()
                    .map(|path| log_hint(path, &spec.redact, "службы ngate"))
                    .unwrap_or_default()
            )));
        }
    }

    let mut command = Command::new("ip");
    command
        .args(["netns", "exec", &ns, spec.program])
        .args(&spec.args)
        .stdout(log_file)
        .stderr(log_err);
    if spec.stdin_secret.is_some() {
        command.stdin(Stdio::piped());
    } else {
        command.stdin(Stdio::null());
    }
    let mut child = command.spawn().map_err(|error| {
        AgentError::TunnelFailed(format!("не удалось запустить {}: {error}", spec.name))
    })?;
    if let Some(secret) = spec.stdin_secret {
        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| AgentError::TunnelFailed(format!("stdin {} недоступен", spec.name)))?;
        stdin.write_all(secret.as_bytes()).map_err(|error| {
            AgentError::TunnelFailed(format!("не удалось передать пароль {}: {error}", spec.name))
        })?;
        drop(stdin);
    }
    handle.tunnel_child = Some(child);

    let deadline = Instant::now() + CONNECT_WAIT;
    let interface_label = if spec.interface.is_empty() {
        "VPN-интерфейс"
    } else {
        spec.interface
    };
    loop {
        if let Some(status) = handle
            .helper_child
            .as_mut()
            .and_then(|child| child.try_wait().ok())
            .flatten()
        {
            return Err(AgentError::TunnelFailed(format!(
                "служба {} завершилась ({status}) до создания {}{}",
                spec.name,
                interface_label,
                helper_log_path
                    .as_deref()
                    .map(|path| log_hint(path, &spec.redact, "службы ngate"))
                    .unwrap_or_default()
            )));
        }
        // Сначала ранняя смерть: иначе системные tunl0/sit0 или гонка выхода
        // могут скрыть исходную ошибку загрузчика/аутентификации.
        if let Some(status) = handle
            .tunnel_child
            .as_mut()
            .and_then(|child| child.try_wait().ok())
            .flatten()
        {
            return Err(AgentError::TunnelFailed(format!(
                "процесс {} завершился ({status}) до создания {}{}",
                spec.name,
                interface_label,
                log_hint(&log_path, &spec.redact, spec.name)
            )));
        }
        if interface_ready(handle, spec.interface) {
            return Ok(());
        }
        if Instant::now() + CONNECT_POLL > deadline {
            return Err(AgentError::TunnelFailed(format!(
                "интерфейс {} не появился за {} с{}",
                interface_label,
                CONNECT_WAIT.as_secs(),
                log_hint(&log_path, &spec.redact, spec.name)
            )));
        }
        tokio::time::sleep(CONNECT_POLL).await;
    }
}

fn prepare_openconnect(args: &UpArgs, run_dir: &Path) -> Result<ConnectorSpec, AgentError> {
    let config_path = run_dir.join("openconnect.conf");
    let mut argv = vec![
        "--config".to_string(),
        utf8_path(&config_path, "OpenConnect")?,
        "--interface".to_string(),
        "tun0".to_string(),
        // SSO/MFA, требующие интерактивного браузера или повторного ввода,
        // завершаются понятной ошибкой вместо бессрочного ожидания.
        "--non-inter".to_string(),
    ];
    let mut stdin_secret = None;
    if let (Some(username), Some(password)) = (&args.username, &args.password) {
        argv.extend([
            "--user".to_string(),
            username.clone(),
            "--passwd-on-stdin".to_string(),
        ]);
        stdin_secret = Some(format!("{password}\n"));
    }
    Ok(ConnectorSpec {
        name: "openconnect",
        program: "openconnect",
        args: argv,
        helper_program: None,
        trusted_root: None,
        config_path,
        config: args.config.clone(),
        interface: "tun0",
        stdin_secret,
        redact: secrets(args),
    })
}

fn prepare_openfortivpn(args: &UpArgs, run_dir: &Path) -> Result<ConnectorSpec, AgentError> {
    let config_path = run_dir.join("openfortivpn.conf");
    let mut config = args.config.clone();
    if let (Some(username), Some(password)) = (&args.username, &args.password) {
        ensure_trailing_newline(&mut config);
        config.push_str(&format!("username = {username}\npassword = {password}\n"));
    }
    Ok(ConnectorSpec {
        name: "openfortivpn",
        program: "openfortivpn",
        args: vec![
            "--config".to_string(),
            utf8_path(&config_path, "openfortivpn")?,
            "--pppd-ifname=ppp0".to_string(),
            "--pppd-accept-remote=1".to_string(),
        ],
        helper_program: None,
        trusted_root: None,
        config_path,
        config,
        interface: "ppp0",
        stdin_secret: None,
        redact: secrets(args),
    })
}

fn prepare_snx_rs(args: &UpArgs, run_dir: &Path) -> Result<ConnectorSpec, AgentError> {
    let config_path = run_dir.join("snx-rs.conf");
    let mut config = args.config.clone();
    ensure_trailing_newline(&mut config);
    // В WSL нет host systemd-resolved: snx-rs должен работать только с
    // resolv.conf текущего network namespace. Пользовательский no-dns
    // остаётся в силе и может отключить изменения полностью.
    config.push_str("dns-resolver=resolv-conf\nno-split-dns=true\nkeychain=false\n");
    if let (Some(username), Some(password)) = (&args.username, &args.password) {
        // Формат snx-rs требует base64. Это кодирование, не шифрование;
        // конфиденциальность обеспечивает tmpfs и режим 0600.
        config.push_str(&format!(
            "user-name={username}\npassword={}\n",
            base64(password.as_bytes())
        ));
    }
    Ok(ConnectorSpec {
        name: "snx-rs",
        program: "snx-rs",
        args: vec![
            "--mode".to_string(),
            "standalone".to_string(),
            "--config-file".to_string(),
            utf8_path(&config_path, "snx-rs")?,
            "--if-name".to_string(),
            "tun0".to_string(),
        ],
        helper_program: None,
        trusted_root: None,
        config_path,
        config,
        interface: "tun0",
        stdin_secret: None,
        redact: secrets(args),
    })
}

fn prepare_ngate(args: &UpArgs, run_dir: &Path) -> Result<ConnectorSpec, AgentError> {
    let config_path = run_dir.join("console_client.ini");
    let (mut config, ignore_crl_errors, trusted_root) = ngate_profile(&args.config)?;
    if let (Some(username), Some(password)) = (&args.username, &args.password) {
        // Официальный шаблон NGate принимает username/password в INI. Это
        // надёжнее интерактивного stdin и не раскрывает пароль в cmdline.
        // Старые значения заменяем, чтобы сохранённые креды имели приоритет.
        config = config
            .lines()
            .filter(|line| {
                let Some((key, _)) = line.split_once('=') else {
                    return true;
                };
                !key.trim().eq_ignore_ascii_case("username")
                    && !key.trim().eq_ignore_ascii_case("password")
            })
            .collect::<Vec<_>>()
            .join("\n");
        ensure_trailing_newline(&mut config);
        config.push_str(&format!("username={username}\npassword={password}\n"));
    }
    let mut argv = vec![
        "--config".to_string(),
        utf8_path(&config_path, "NGate")?,
        "--verbose".to_string(),
        // Агент не имеет интерактивного терминала: недостающие параметры
        // должны дать понятную ошибку, а не попытку чтения из stdin.
        "--non-interactive".to_string(),
    ];
    if ignore_crl_errors {
        // У внутреннего УЦ может не быть CDP/CRL. Это осознанное исключение
        // только для конкретного профиля; проверка сертификата шлюза остаётся.
        argv.push("--ignore".to_string());
    }
    Ok(ConnectorSpec {
        name: "ngate",
        program: "/opt/cprongate/ngateconsoleclient",
        args: argv,
        helper_program: Some("/opt/cprongate/ngatetun"),
        trusted_root,
        config_path,
        config,
        interface: "",
        stdin_secret: None,
        redact: secrets(args),
    })
}

/// Извлекает служебные директивы Погребка, не передавая их официальному
/// клиенту NGate. Сертификат — публичные DER/PEM-данные в base64; логин,
/// пароль и PIN в этой директиве не переносятся.
fn ngate_profile(config: &str) -> Result<(String, bool, Option<Vec<u8>>), AgentError> {
    const MAX_CERTIFICATE_SIZE: usize = 2 * 1024 * 1024;
    let mut ignore = false;
    let mut encoded_root = None;
    let filtered = config
        .lines()
        .filter(|line| {
            let Some((key, value)) = line.split_once('=') else {
                return true;
            };
            let key = key.trim();
            if key.eq_ignore_ascii_case("pogrebokIgnoreCrlErrors") {
                ignore = matches!(value.trim(), "true" | "1" | "yes");
                return false;
            }
            if key.eq_ignore_ascii_case("pogrebokTrustedRootBase64") {
                encoded_root = Some(value.trim().to_string());
                return false;
            }
            true
        })
        .collect::<Vec<_>>()
        .join("\n");
    let trusted_root = match encoded_root {
        None => None,
        Some(encoded) if encoded.is_empty() => {
            return Err(AgentError::InvalidConfig(
                "сертификат сервера NGate пуст".to_string(),
            ));
        }
        Some(encoded) => {
            use base64::Engine as _;
            let decoded = base64::engine::general_purpose::STANDARD
                .decode(encoded)
                .map_err(|_| {
                    AgentError::InvalidConfig(
                        "сертификат сервера NGate повреждён: ожидается base64".to_string(),
                    )
                })?;
            if decoded.is_empty() || decoded.len() > MAX_CERTIFICATE_SIZE {
                return Err(AgentError::InvalidConfig(
                    "сертификат сервера NGate пуст или превышает 2 МиБ".to_string(),
                ));
            }
            let is_der = decoded.first() == Some(&0x30);
            let is_pem = String::from_utf8_lossy(&decoded).contains("-----BEGIN CERTIFICATE-----");
            if !is_der && !is_pem {
                return Err(AgentError::InvalidConfig(
                    "сертификат сервера NGate должен быть в формате DER или PEM".to_string(),
                ));
            }
            Some(decoded)
        }
    };
    let mut filtered = filtered;
    if config.ends_with('\n') && !filtered.is_empty() {
        filtered.push('\n');
    }
    Ok((filtered, ignore, trusted_root))
}

/// Устанавливает публичный корень в общий CSP store NGate-appliance. Store
/// общий для network namespace, поэтому сертификаты не удаляются при остановке:
/// иначе одна бутылка могла бы нарушить другую. Повторный запуск идемпотентно
/// устанавливает тот же публичный сертификат, закрытые ключи здесь отсутствуют.
fn install_ngate_trusted_root(config_path: &Path, certificate: &[u8]) -> Result<(), AgentError> {
    let path = config_path.with_file_name("ngate-trusted-root.cer");
    std::fs::write(&path, certificate)?;
    set_mode(&path, 0o600)?;
    let path = utf8_path(&path, "NGate")?;
    run_cmd(
        "/opt/cprocsp/bin/amd64/certmgr",
        &["-install", "-store", "mRoot", "-file", &path],
    )
    .map_err(|error| {
        AgentError::TunnelFailed(format!(
            "не удалось установить сертификат сервера NGate в хранилище КриптоПро: {error}"
        ))
    })?;
    Ok(())
}

/// Проверяет заданный интерфейс либо, для NGate, появление настоящего
/// туннеля. Встроенные tunl0/sit0 и служебный veth бутылки не считаются VPN.
fn interface_ready(handle: &NetnsHandle, expected: &str) -> bool {
    if !expected.is_empty() {
        return run_in_ns(&handle.ns_name, &["ip", "link", "show", "dev", expected]).is_ok();
    }
    let Ok(output) = run_in_ns(&handle.ns_name, &["ip", "-o", "link", "show"]) else {
        return false;
    };
    ngate_interface_ready(&output)
}

fn ngate_interface_ready(output: &str) -> bool {
    output.lines().any(|line| {
        line.split(':').nth(1).map(str::trim).is_some_and(|name| {
            let name = name.split('@').next().unwrap_or(name);
            ["tun", "tap"].iter().any(|prefix| {
                name.strip_prefix(prefix).is_some_and(|suffix| {
                    !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit())
                })
            })
        })
    })
}

fn validate_credentials(args: &UpArgs) -> Result<(), AgentError> {
    if args.username.is_some() != args.password.is_some() {
        return Err(AgentError::InvalidConfig(
            "логин и пароль должны быть заданы вместе".to_string(),
        ));
    }
    if let Some(username) = &args.username {
        single_line(username, "логин")?;
    }
    if let Some(password) = &args.password {
        single_line(password, "пароль")?;
    }
    Ok(())
}

fn single_line(value: &str, label: &str) -> Result<(), AgentError> {
    if value.contains(['\r', '\n', '\0']) {
        Err(AgentError::InvalidConfig(format!(
            "{label} не должен содержать перевод строки или NUL"
        )))
    } else {
        Ok(())
    }
}

fn secrets(args: &UpArgs) -> Vec<String> {
    [&args.username, &args.password]
        .into_iter()
        .flatten()
        .filter(|value| !value.is_empty())
        .cloned()
        .collect()
}

fn utf8_path(path: &Path, connector: &str) -> Result<String, AgentError> {
    path.to_str()
        .map(str::to_string)
        .ok_or_else(|| AgentError::InvalidConfig(format!("путь конфига {connector} не UTF-8")))
}

fn ensure_trailing_newline(text: &mut String) {
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
}

/// Последние восемь строк журнала с удалением кредов.
fn log_hint(path: &Path, secrets: &[String], name: &str) -> String {
    let Ok(mut text) = std::fs::read_to_string(path) else {
        return String::new();
    };
    for secret in secrets {
        text = text.replace(secret, "<скрыто>");
    }
    let lines: Vec<&str> = text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect();
    if lines.is_empty() {
        return String::new();
    }
    let tail = lines[lines.len().saturating_sub(8)..].join("\n");
    format!(". Последние строки лога {name}:\n{tail}")
}

/// Стандартная base64-форма пароля конфигурации snx-rs.
fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let value = (u32::from(chunk[0]) << 16)
            | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8)
            | u32::from(*chunk.get(2).unwrap_or(&0));
        out.push(ALPHABET[((value >> 18) & 63) as usize] as char);
        out.push(ALPHABET[((value >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            ALPHABET[((value >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            ALPHABET[(value & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(protocol: TunnelProtocol, config: &str) -> UpArgs {
        UpArgs {
            id: "office-a".to_string(),
            protocol,
            config: config.to_string(),
            dns: None,
            socks5_port: 0,
            forwards: vec![],
            instance: 1,
            username: Some("user@corp".to_string()),
            password: Some("s3cret".to_string()),
            otp: false,
        }
    }

    #[test]
    fn openconnect_uses_config_fixed_interface_and_stdin_password() {
        let spec = prepare(
            &args(TunnelProtocol::OpenConnect, "server=vpn.example\n"),
            Path::new("/run/bottles/office-a"),
        )
        .unwrap();
        assert_eq!(spec.program, "openconnect");
        assert_eq!(spec.interface, "tun0");
        assert!(spec.args.contains(&"--passwd-on-stdin".to_string()));
        assert_eq!(spec.stdin_secret.as_deref(), Some("s3cret\n"));
        assert!(!spec.args.iter().any(|arg| arg.contains("s3cret")));
        assert_eq!(spec.config, "server=vpn.example\n");
    }

    #[test]
    fn openconnect_without_credentials_never_waits_for_input() {
        let mut args = args(TunnelProtocol::OpenConnect, "server=vpn.example\n");
        args.username = None;
        args.password = None;
        let spec = prepare(&args, Path::new("/run/bottles/office-a")).unwrap();
        assert!(spec.args.contains(&"--non-inter".to_string()));
        assert_eq!(spec.stdin_secret, None);
        assert!(!spec.args.contains(&"--passwd-on-stdin".to_string()));
    }

    #[test]
    fn openfortivpn_appends_credentials_only_to_secret_config() {
        let spec = prepare(
            &args(
                TunnelProtocol::Openfortivpn,
                "host = vpn.example\nport = 443",
            ),
            Path::new("/run/bottles/office-a"),
        )
        .unwrap();
        assert_eq!(spec.interface, "ppp0");
        assert!(spec.args.contains(&"--pppd-ifname=ppp0".to_string()));
        assert!(spec
            .config
            .ends_with("username = user@corp\npassword = s3cret\n"));
        assert!(!spec.args.iter().any(|arg| arg.contains("s3cret")));
    }

    #[test]
    fn snx_rs_encodes_password_and_uses_namespace_dns_backend() {
        let spec = prepare(
            &args(
                TunnelProtocol::SnxRs,
                "server-name=vpn.example\nlogin-type=vpn_Username_Password\n",
            ),
            Path::new("/run/bottles/office-a"),
        )
        .unwrap();
        assert_eq!(spec.program, "snx-rs");
        assert_eq!(spec.interface, "tun0");
        assert!(spec.config.contains("password=czNjcmV0\n"));
        assert!(spec.config.contains("dns-resolver=resolv-conf\n"));
        assert!(spec.config.contains("no-split-dns=true\n"));
        assert!(!spec.config.contains("password=s3cret"));
        assert!(!spec
            .args
            .iter()
            .any(|arg| arg.contains("s3cret") || arg.contains("czNjcmV0")));
    }

    #[test]
    fn credentials_must_be_paired_and_single_line() {
        let mut unpaired = args(TunnelProtocol::OpenConnect, "server=vpn.example\n");
        unpaired.password = None;
        assert!(prepare(&unpaired, Path::new("/tmp")).is_err());

        for protocol in [
            TunnelProtocol::OpenConnect,
            TunnelProtocol::Openfortivpn,
            TunnelProtocol::SnxRs,
            TunnelProtocol::Ngate,
        ] {
            let mut injected = args(protocol, "server=vpn.example\n");
            injected.password = Some("secret\nmalicious=true".to_string());
            let error = prepare(&injected, Path::new("/tmp"))
                .unwrap_err()
                .to_string();
            assert!(error.contains("перевод строки"));
            assert!(!error.contains("secret"));
        }
    }

    #[test]
    fn ngate_uses_official_console_and_credentials_only_in_secret_config() {
        let spec = prepare(
            &args(
                TunnelProtocol::Ngate,
                "url=https://vpn.example\nusername=old-user\npassword=old-password\n",
            ),
            Path::new("/run/bottles/office-a"),
        )
        .unwrap();
        assert_eq!(spec.program, "/opt/cprongate/ngateconsoleclient");
        assert_eq!(spec.helper_program, Some("/opt/cprongate/ngatetun"));
        assert_eq!(spec.interface, "");
        assert!(spec.args.contains(&"--verbose".to_string()));
        assert!(spec.args.contains(&"--non-interactive".to_string()));
        assert_eq!(spec.stdin_secret, None);
        assert_eq!(
            spec.config,
            "url=https://vpn.example\nusername=user@corp\npassword=s3cret\n"
        );
        assert!(!spec.args.iter().any(|arg| {
            arg == "-u"
                || arg == "--username"
                || arg == "-p"
                || arg == "--password"
                || arg.contains("user@corp")
                || arg.contains("s3cret")
        }));

        let mut cert_only = args(TunnelProtocol::Ngate, "[connection]\n");
        cert_only.username = None;
        cert_only.password = None;
        let spec = prepare(&cert_only, Path::new("/run/bottles/office-a")).unwrap();
        assert!(spec.args.contains(&"--non-interactive".to_string()));
        assert_eq!(spec.stdin_secret, None);
    }

    #[test]
    fn ngate_ignore_crl_is_opt_in_and_directive_is_not_passed_to_client() {
        let default_spec = prepare(
            &args(TunnelProtocol::Ngate, "url=https://vpn.example\n"),
            Path::new("/run/bottles/office-a"),
        )
        .unwrap();
        assert!(!default_spec.args.contains(&"--ignore".to_string()));

        let mut crl_args = args(
            TunnelProtocol::Ngate,
            "url=https://vpn.example\npogrebokIgnoreCrlErrors=true\nkeepSession=true\n",
        );
        crl_args.username = None;
        crl_args.password = None;
        let spec = prepare(&crl_args, Path::new("/run/bottles/office-a")).unwrap();
        assert!(spec.args.contains(&"--ignore".to_string()));
        assert_eq!(spec.config, "url=https://vpn.example\nkeepSession=true\n");
    }

    #[test]
    fn ngate_trusted_root_is_decoded_and_not_passed_to_client() {
        let mut root_args = args(
            TunnelProtocol::Ngate,
            "url=https://vpn.example\npogrebokTrustedRootBase64=MAoCAQE=\nkeepSession=true\n",
        );
        root_args.username = None;
        root_args.password = None;
        let spec = prepare(&root_args, Path::new("/run/bottles/office-a")).unwrap();
        assert_eq!(spec.trusted_root, Some(vec![0x30, 0x0a, 0x02, 0x01, 0x01]));
        assert_eq!(spec.config, "url=https://vpn.example\nkeepSession=true\n");

        let invalid = args(
            TunnelProtocol::Ngate,
            "url=https://vpn.example\npogrebokTrustedRootBase64=not-base64!\n",
        );
        let error = prepare(&invalid, Path::new("/run/bottles/office-a")).unwrap_err();
        assert!(error.to_string().contains("base64"));
    }

    #[test]
    fn ngate_readiness_ignores_kernel_and_service_interfaces() {
        let initial = "1: lo: <LOOPBACK,UP> mtu 65536\n\
                       2: tunl0@NONE: <NOARP> mtu 1480\n\
                       3: sit0@NONE: <NOARP> mtu 1480\n\
                       4: b1@if5: <BROADCAST,UP> mtu 1500\n";
        assert!(!ngate_interface_ready(initial));
        assert!(ngate_interface_ready(&format!(
            "{initial}5: tun0: <POINTOPOINT,UP> mtu 1400\n"
        )));
        assert!(ngate_interface_ready(&format!(
            "{initial}5: tap7@if9: <BROADCAST,UP> mtu 1500\n"
        )));
        assert!(!ngate_interface_ready(&format!(
            "{initial}5: tun: <POINTOPOINT> mtu 1400\n"
        )));
        assert!(!ngate_interface_ready(&format!(
            "{initial}5: tunnel0: <POINTOPOINT> mtu 1400\n"
        )));
    }

    #[test]
    fn base64_matches_standard_vectors() {
        for (plain, encoded) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(base64(plain.as_bytes()), encoded);
        }
    }

    #[test]
    fn log_hint_redacts_all_credentials_and_limits_tail() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("connector.log");
        let mut text = (1..=10).map(|n| format!("line {n}\n")).collect::<String>();
        text.push_str("password s3cret for user@corp\n");
        std::fs::write(&path, text).unwrap();
        let hint = log_hint(
            &path,
            &["user@corp".to_string(), "s3cret".to_string()],
            "test",
        );
        assert!(!hint.contains("s3cret"));
        assert!(!hint.contains("user@corp"));
        assert!(hint.contains("<скрыто>"));
        assert!(hint.contains("line 4"));
        assert!(!hint.contains("line 3\n"));
    }
}
