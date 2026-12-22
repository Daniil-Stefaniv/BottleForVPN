//! Общий жизненный цикл процессных VPN-коннекторов.
//!
//! Каждый коннектор превращает [`UpArgs`] в неизменяемый [`ConnectorSpec`]:
//! самодостаточный конфиг в tmpfs, имя программы, аргументы без паролей и
//! ожидаемый интерфейс. Дальше один runner запускает процесс в namespace,
//! при необходимости передаёт секрет через stdin, ждёт интерфейс и
//! диагностирует ранний выход по sanitized-хвосту журнала.

use std::io::Write;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bottle_core::profile::TunnelProtocol;
use bottle_core::protocol::UpArgs;
use tokio_util::sync::CancellationToken;

use crate::bottles::{write_pid_file, write_secret_file};
use crate::error::AgentError;
use crate::netns::{acquire_openconnect_gateway, run_cmd, run_in_ns, set_mode, NetnsHandle};
use crate::otp::OtpBroker;

const CONNECT_WAIT: Duration = Duration::from_secs(60);
const CONNECT_POLL: Duration = Duration::from_secs(1);
// Только для явно выбранной legacy-бутылки: старые Cisco могут ограничивать
// TLS версией 1.2 и использовать DH-группу, отклоняемую OpenSSL SECLEVEL=2.
const OPENSSL_TLS12_CONFIG: &str = "openssl_conf = openssl_init\n\n\
[openssl_init]\n\
ssl_conf = ssl_sect\n\n\
[ssl_sect]\n\
system_default = system_default_sect\n\n\
[system_default_sect]\n\
MaxProtocol = TLSv1.2\n\
CipherString = DEFAULT:@SECLEVEL=1\n";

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
    /// Первичный пароль OpenConnect. В OTP-режиме канал остаётся открытым для ответа.
    pub stdin_secret: Option<String>,
    /// Разрешить фактические интерактивные запросы OpenConnect.
    pub interactive_otp: bool,
    /// Обойти несовместимость старого Cisco-шлюза с TLS 1.3 через OpenSSL config.
    pub openconnect_tls12: bool,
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
pub async fn launch(
    handle: &mut NetnsHandle,
    mut spec: ConnectorSpec,
    otp: Option<Arc<OtpBroker>>,
    cancel: CancellationToken,
) -> Result<(), AgentError> {
    write_secret_file(&spec.config_path, &spec.config)?;
    let openconnect_root_ns =
        prepare_openconnect_tls12_netns(&handle.ns_name, handle.slot.idx, &mut spec)?;
    if openconnect_root_ns {
        let host = openconnect_server_host(&spec.config)?;
        let gateway = resolve_openconnect_gateway(&host)?;
        acquire_openconnect_gateway(handle, gateway)?;
        // DNS может вернуть несколько адресов: закрепляем именно тот IPv4,
        // для которого установлен scoped route с MTU 1400.
        spec.args
            .extend(["--resolve".to_string(), format!("{host}:{gateway}")]);
    }
    let openssl_conf = if spec.openconnect_tls12 {
        let path = spec.config_path.with_file_name("openssl-tls12.cnf");
        std::fs::write(&path, OPENSSL_TLS12_CONFIG)?;
        set_mode(&path, 0o600)?;
        Some(path)
    } else {
        None
    };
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

    let mut command = if openconnect_root_ns {
        // Отдельные старые Cisco-шлюзы не отвечают на ClientHello, прошедший
        // через дополнительный namespace/NAT. TLS и TCP остаются в рабочей
        // сети WSL, но созданный TUN целиком принадлежит namespace бутылки.
        Command::new(spec.program)
    } else {
        let mut command = Command::new("ip");
        command.args(["netns", "exec", &ns, spec.program]);
        command
    };
    command.args(&spec.args).stdout(log_file).stderr(log_err);
    if let Some(path) = &openssl_conf {
        command.env("OPENSSL_CONF", path);
    }
    if spec.stdin_secret.is_some() || spec.interactive_otp {
        command.stdin(Stdio::piped());
    } else {
        command.stdin(Stdio::null());
    }
    let mut child = command.spawn().map_err(|error| {
        AgentError::TunnelFailed(format!("не удалось запустить {}: {error}", spec.name))
    })?;
    let mut child_stdin = child.stdin.take();
    if let Some(secret) = spec.stdin_secret {
        let stdin = child_stdin
            .as_mut()
            .ok_or_else(|| AgentError::TunnelFailed(format!("stdin {} недоступен", spec.name)))?;
        stdin.write_all(secret.as_bytes()).map_err(|error| {
            AgentError::TunnelFailed(format!("не удалось передать пароль {}: {error}", spec.name))
        })?;
    }
    if !spec.interactive_otp {
        child_stdin = None;
    }
    handle.tunnel_child = Some(child);

    let mut deadline = Instant::now() + CONNECT_WAIT;
    let mut prompts = OpenConnectPromptTracker::default();
    let interface_label = if spec.interface.is_empty() {
        "VPN-интерфейс"
    } else {
        spec.interface
    };
    loop {
        if cancel.is_cancelled() {
            return Err(AgentError::TunnelFailed(
                "запуск отменён пользователем".to_string(),
            ));
        }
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
        if spec.interactive_otp {
            let text = std::fs::read_to_string(&log_path).unwrap_or_default();
            if let Some(prompt) = prompts.next(&text) {
                let broker = otp.as_ref().ok_or_else(|| {
                    AgentError::TunnelFailed("интерактивный адаптер OpenConnect недоступен".into())
                })?;
                let (_challenge, response) = broker.request(prompt).map_err(|error| {
                    AgentError::TunnelFailed(format!(
                        "не удалось запросить одноразовый код OpenConnect: {error}"
                    ))
                })?;
                let code = tokio::select! {
                    () = cancel.cancelled() => None,
                    response = response => response.ok().flatten(),
                };
                let Some(code) = code else {
                    return Err(AgentError::TunnelFailed(
                        "ввод одноразового кода отменён пользователем".to_string(),
                    ));
                };
                let stdin = child_stdin.as_mut().ok_or_else(|| {
                    AgentError::TunnelFailed("stdin OpenConnect уже закрыт".to_string())
                })?;
                stdin
                    .write_all(format!("{}\n", code.expose()).as_bytes())
                    .map_err(|error| {
                        AgentError::TunnelFailed(format!(
                            "не удалось передать одноразовый код OpenConnect: {error}"
                        ))
                    })?;
                // Время ожидания пользователя не расходует сетевой таймаут.
                deadline = Instant::now() + CONNECT_WAIT;
            }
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

/// Для legacy Cisco запускает OpenConnect в default network namespace и
/// переносит его TUN в бутылку до настройки адресов, DNS и маршрутов.
/// Возвращает `true`, если runner должен запустить клиент вне `ip netns exec`.
fn prepare_openconnect_tls12_netns(
    ns_name: &str,
    slot_idx: u8,
    spec: &mut ConnectorSpec,
) -> Result<bool, AgentError> {
    if spec.name != "openconnect" || !spec.openconnect_tls12 {
        return Ok(false);
    }

    // Имя короткое и уникальное среди одновременно запущенных бутылок.
    // После переноса интерфейс получает привычное имя tun0 уже внутри ns.
    let root_interface = format!("pogtun{slot_idx}");
    let interface_idx = spec
        .args
        .iter()
        .position(|arg| arg == "--interface")
        .filter(|idx| spec.args.get(idx + 1).is_some_and(|value| value == "tun0"))
        .ok_or_else(|| {
            AgentError::InvalidConfig("не найден интерфейс tun0 OpenConnect".to_string())
        })?;
    spec.args[interface_idx + 1] = root_interface;

    let script_path = spec.config_path.with_file_name("openconnect-netns.sh");
    let script = openconnect_netns_script(ns_name);
    std::fs::write(&script_path, script)?;
    set_mode(&script_path, 0o700)?;
    // В WSL `/run` смонтирован с `noexec`: прямой запуск даже root-скрипта
    // 0700 завершается EACCES. `/bin/sh` читает файл без exec mmap, поэтому
    // секретный каталог 0700 и сам сценарий остаются недоступны другим пользователям.
    spec.args.extend([
        "--script".to_string(),
        format!("/bin/sh {}", utf8_path(&script_path, "OpenConnect")?),
        "--verbose".to_string(),
    ]);
    Ok(true)
}

/// Namespace создаётся только после `validate_id`, поэтому его имя безопасно
/// встраивать в одинарные кавычки. Секреты в этот исполняемый файл не попадают.
fn openconnect_netns_script(ns_name: &str) -> String {
    format!(
        r#"#!/bin/sh
set -eu
ns='{ns_name}'
case "${{reason:-}}" in
  pre-init)
    exec /etc/vpnc/vpnc-script
    ;;
  connect)
    ip link set dev "$TUNDEV" netns "$ns"
    ip netns exec "$ns" ip link set dev "$TUNDEV" name tun0
    TUNDEV=tun0
    export TUNDEV
    exec ip netns exec "$ns" /etc/vpnc/vpnc-script
    ;;
  reconnect|disconnect)
    if ! ip netns exec "$ns" ip link show dev tun0 >/dev/null 2>&1; then
      exit 0
    fi
    TUNDEV=tun0
    export TUNDEV
    exec ip netns exec "$ns" /etc/vpnc/vpnc-script
    ;;
  *)
    exit 0
    ;;
esac
"#
    )
}

#[derive(Default)]
struct OpenConnectPromptTracker {
    password_seen: usize,
    otp_seen: usize,
}

impl OpenConnectPromptTracker {
    /// Находит только новый фактический запрос. Первый `Password:` потребляет
    /// сохранённый пароль; следующий такой запрос считается challenge второго фактора.
    fn next(&mut self, text: &str) -> Option<String> {
        let mut passwords = Vec::new();
        let mut otp_prompts = Vec::new();
        for raw in text.split('\n') {
            let line = raw.trim();
            if !line.ends_with(':') {
                continue;
            }
            let lower = line.to_lowercase();
            if is_openconnect_otp_prompt(&lower) {
                otp_prompts.push(line.to_string());
            } else if lower == "password:" || lower.ends_with(" password:") {
                passwords.push(line.to_string());
            }
        }

        let previous_otp = self.otp_seen;
        self.otp_seen = otp_prompts.len();
        if otp_prompts.len() > previous_otp {
            return otp_prompts.get(previous_otp).cloned();
        }
        let previous_passwords = self.password_seen;
        self.password_seen = passwords.len();
        if passwords.len() > previous_passwords && passwords.len() > 1 {
            return passwords.get(previous_passwords).cloned();
        }
        None
    }
}

fn is_openconnect_otp_prompt(lower: &str) -> bool {
    [
        "otp",
        "one-time",
        "one time",
        "passcode",
        "token",
        "verification code",
        "authenticator",
        "security code",
        "second factor",
        "2fa",
        "одноразов",
        "код",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

/// Извлекает служебные директивы Погребка, не передавая их OpenConnect.
fn openconnect_profile(config: &str) -> Result<(String, bool), AgentError> {
    let mut tls12 = false;
    let mut lines = Vec::new();
    for line in config.lines() {
        let is_tls = line
            .split_once('=')
            .is_some_and(|(key, _)| key.trim().eq_ignore_ascii_case("pogrebokTlsMax"));
        if !is_tls {
            lines.push(line);
            continue;
        }
        let value = line
            .split_once('=')
            .map(|(_, value)| value.trim())
            .unwrap_or_default();
        match value.to_ascii_lowercase().as_str() {
            "1.2" | "tlsv1.2" => tls12 = true,
            "" | "auto" | "default" => tls12 = false,
            _ => {
                return Err(AgentError::InvalidConfig(
                    "pogrebokTlsMax: поддерживаются auto и TLSv1.2".to_string(),
                ));
            }
        }
    }
    let mut filtered = lines.join("\n");
    if config.ends_with('\n') && !filtered.is_empty() {
        filtered.push('\n');
    }
    Ok((filtered, tls12))
}

/// Возвращает host директивы `server`, отбрасывая схему, порт и путь.
/// Нужен только legacy-режиму: обычный OpenConnect сам разрешает endpoint.
fn openconnect_server_host(config: &str) -> Result<String, AgentError> {
    let server = config
        .lines()
        .find_map(|line| {
            let (key, value) = line.split_once('=')?;
            key.trim()
                .eq_ignore_ascii_case("server")
                .then(|| value.trim())
        })
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            AgentError::InvalidConfig(
                "для OpenConnect с TLS 1.2 укажите директиву server".to_string(),
            )
        })?;
    let authority = server
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(server)
        .split('/')
        .next()
        .unwrap_or_default();
    let host = match authority.rsplit_once(':') {
        Some((host, port))
            if !host.contains(':')
                && !port.is_empty()
                && port.bytes().all(|byte| byte.is_ascii_digit()) =>
        {
            host
        }
        _ => authority,
    };
    if host.is_empty()
        || host.starts_with('[')
        || host.contains([':', '@'])
        || host.bytes().any(|byte| byte.is_ascii_whitespace())
    {
        return Err(AgentError::InvalidConfig(
            "server OpenConnect должен содержать IPv4 или DNS-имя без userinfo; для legacy TLS 1.2 нужен IPv4-compatible endpoint".to_string(),
        ));
    }
    Ok(host.to_string())
}

/// Разрешает VPN endpoint в default namespace до запуска OpenConnect.
/// Внутренний DNS бутылки здесь ещё недоступен, поэтому используется DNS WSL.
fn resolve_openconnect_gateway(host: &str) -> Result<Ipv4Addr, AgentError> {
    if let Ok(ip) = host.parse::<Ipv4Addr>() {
        return Ok(ip);
    }
    let output = run_cmd("timeout", &["8", "getent", "ahostsv4", host])?;
    output
        .lines()
        .filter_map(|line| line.split_whitespace().next())
        .find_map(|value| value.parse::<Ipv4Addr>().ok())
        .ok_or_else(|| {
            AgentError::TunnelFailed(format!(
                "не удалось разрешить IPv4-адрес VPN-шлюза {host} через DNS WSL"
            ))
        })
}

fn prepare_openconnect(args: &UpArgs, run_dir: &Path) -> Result<ConnectorSpec, AgentError> {
    let config_path = run_dir.join("openconnect.conf");
    let (config, openconnect_tls12) = openconnect_profile(&args.config)?;
    let mut argv = vec![
        "--config".to_string(),
        utf8_path(&config_path, "OpenConnect")?,
        "--interface".to_string(),
        "tun0".to_string(),
    ];
    if !args.otp {
        // Без включённого MFA сохраняем прежнее поведение: отсутствующие
        // параметры и SSO завершаются понятной ошибкой, а не ждут ввод.
        argv.push("--non-inter".to_string());
    } else if args.username.is_none() || args.password.is_none() {
        return Err(AgentError::InvalidConfig(
            "для OpenConnect со вторым фактором сохраните логин и пароль".to_string(),
        ));
    }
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
        config,
        interface: "tun0",
        stdin_secret,
        interactive_otp: args.otp,
        openconnect_tls12,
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
        interactive_otp: false,
        openconnect_tls12: false,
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
        interactive_otp: false,
        openconnect_tls12: false,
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
        interactive_otp: false,
        openconnect_tls12: false,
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
    fn openconnect_tls12_directive_is_applied_but_not_passed_to_client() {
        let spec = prepare(
            &args(
                TunnelProtocol::OpenConnect,
                "server=vpn.example\npogrebokTlsMax=TLSv1.2\nno-dtls=true\n",
            ),
            Path::new("/run/bottles/office-a"),
        )
        .unwrap();
        assert!(spec.openconnect_tls12);
        assert_eq!(spec.config, "server=vpn.example\nno-dtls=true\n");
        assert!(OPENSSL_TLS12_CONFIG.contains("MaxProtocol = TLSv1.2"));
        assert!(OPENSSL_TLS12_CONFIG.contains("CipherString = DEFAULT:@SECLEVEL=1"));

        let invalid = prepare(
            &args(
                TunnelProtocol::OpenConnect,
                "server=vpn.example\npogrebokTlsMax=SSLv3\n",
            ),
            Path::new("/run/bottles/office-a"),
        )
        .unwrap_err();
        assert!(invalid.to_string().contains("TLSv1.2"));
    }

    #[test]
    fn openconnect_legacy_extracts_host_and_pins_literal_gateway() {
        assert_eq!(
            openconnect_server_host("server = https://vpn.example.com:444/path\n").unwrap(),
            "vpn.example.com"
        );
        assert_eq!(
            openconnect_server_host("server=vpn.example.com\n").unwrap(),
            "vpn.example.com"
        );
        assert_eq!(
            resolve_openconnect_gateway("192.0.2.10").unwrap(),
            Ipv4Addr::new(192, 0, 2, 10)
        );
        assert!(openconnect_server_host("no-dtls\n").is_err());
        assert!(openconnect_server_host("server=https://user@vpn.example.com\n").is_err());
        assert!(openconnect_server_host("server=https://[2001:db8::1]\n").is_err());
    }

    #[test]
    fn openconnect_tls12_uses_unique_root_interface_and_moves_tun_into_bottle() {
        let tmp = tempfile::tempdir().unwrap();
        let mut spec = prepare(
            &args(
                TunnelProtocol::OpenConnect,
                "server=vpn.example\npogrebokTlsMax=TLSv1.2\n",
            ),
            tmp.path(),
        )
        .unwrap();

        assert!(prepare_openconnect_tls12_netns("bottle-office-a", 7, &mut spec).unwrap());
        let interface = spec
            .args
            .windows(2)
            .find(|pair| pair[0] == "--interface")
            .map(|pair| pair[1].as_str());
        assert_eq!(interface, Some("pogtun7"));
        assert!(spec.args.contains(&"--script".to_string()));
        assert!(spec.args.contains(&"--verbose".to_string()));
        assert!(!spec.args.iter().any(|arg| arg.contains("s3cret")));

        let script_path = tmp.path().join("openconnect-netns.sh");
        let script_arg = spec
            .args
            .windows(2)
            .find(|pair| pair[0] == "--script")
            .map(|pair| pair[1].as_str())
            .unwrap();
        assert_eq!(
            script_arg,
            format!("/bin/sh {}", script_path.to_str().unwrap()),
            "скрипт в noexec /run должен читаться через /bin/sh"
        );
        let script = std::fs::read_to_string(script_path).unwrap();
        assert!(script.contains("ns='bottle-office-a'"));
        assert!(script.contains("pre-init)\n    exec /etc/vpnc/vpnc-script"));
        assert!(script.contains("ip link set dev \"$TUNDEV\" netns \"$ns\""));
        assert!(script.contains("ip link set dev \"$TUNDEV\" name tun0"));
        assert!(script.contains("reconnect|disconnect)"));
        assert!(script.contains("TUNDEV=tun0"));
        assert!(!script.contains("s3cret"));
        assert!(!script.contains("user@corp"));
    }

    #[test]
    fn openconnect_without_tls12_keeps_namespace_launch_unchanged() {
        let tmp = tempfile::tempdir().unwrap();
        let mut spec = prepare(
            &args(TunnelProtocol::OpenConnect, "server=vpn.example\n"),
            tmp.path(),
        )
        .unwrap();
        let original_args = spec.args.clone();

        assert!(!prepare_openconnect_tls12_netns("bottle-office-a", 7, &mut spec).unwrap());
        assert_eq!(spec.args, original_args);
        assert!(!tmp.path().join("openconnect-netns.sh").exists());
    }

    #[test]
    fn openconnect_otp_keeps_stdin_interactive_and_requires_primary_credentials() {
        let mut interactive = args(TunnelProtocol::OpenConnect, "server=vpn.example\n");
        interactive.otp = true;
        let spec = prepare(&interactive, Path::new("/run/bottles/office-a")).unwrap();
        assert!(spec.interactive_otp);
        assert!(!spec.args.contains(&"--non-inter".to_string()));
        assert_eq!(spec.stdin_secret.as_deref(), Some("s3cret\n"));

        interactive.username = None;
        interactive.password = None;
        let error = prepare(&interactive, Path::new("/run/bottles/office-a")).unwrap_err();
        assert!(error.to_string().contains("сохраните логин и пароль"));
    }

    #[test]
    fn openconnect_prompt_tracker_ignores_initial_password_and_detects_new_challenges() {
        let mut tracker = OpenConnectPromptTracker::default();
        let initial = "Please enter your username and password.\nPassword:";
        assert_eq!(tracker.next(initial), None);
        assert_eq!(tracker.next(initial), None);

        let second =
            format!("{initial}\nLogin failed\nPlease enter your username and password.\nPassword:");
        assert_eq!(tracker.next(&second).as_deref(), Some("Password:"));
        assert_eq!(tracker.next(&second), None);

        let token = format!("{second}\nEnter your OTP token:");
        assert_eq!(
            tracker.next(&token).as_deref(),
            Some("Enter your OTP token:")
        );
        assert_eq!(tracker.next(&token), None);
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
