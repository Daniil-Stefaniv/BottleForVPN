//! Жизненный цикл env-бутылки: оркестрация по спеке §7.1.
//!
//! [`BottleManager::start`] резервирует порты на `127.0.0.1`, поднимает
//! бутылку в аплаенсе (`Up` → `Ready`) и перестраивает зарезервированные
//! слушатели на [`serve_forward`] `127.0.0.1:port → vm_ip:port`; `stop`
//! отправляет агенту `Down` и гасит задачи и слушатели. Демон всегда
//! резолвит порты сам (диапазон 49152–65535 при автоподборе) — агенту
//! уходят только конкретные номера, `socks5_port = 0` не отправляется.
//!
//! Протокол v2: `Up` и `Down` несут instance-поколение бутылки. Номер —
//! `(boot_seed << 20) | counter`: старшие биты читаются из файла
//! `<data>/generation-seed` при старте демона (персистентные поколения,
//! T11) и различаются у любых двух запусков, младшие 20 бит — монотонный
//! счётчик стартов в пределах запуска. Агент опускает бутылку только
//! `Down` с сохранным поколением — `Down` проигравшего рестарта получает
//! `STALE_INSTANCE` и не гасит живую бутылку победителя.
//!
//! Живучесть (T11, спека §9): health-цикл ([`BottleManager::health_pass`],
//! период [`HEALTH_CHECK_PERIOD`]) опрашивает агента; смерть агента
//! переводит env-бутылки в `Degraded` (локальная метка — бутылки не
//! трогаем, WSL лежит), воскрешение сверяет их фактический статус: живой
//! туннель принимается без перезапуска, а потерянный пере-поднимается
//! (новые порты, свежий конфиг, новое поколение; призраки в аплаенсе гасит
//! `Down` старого поколения). Host-бутылки цикл проверяет по живости их
//! собственного интерфейса (рулинг префлайта: не слепой stop). Смерть
//! relay-задачи (не по остановке) помечает бутылку `Degraded{причина}`.
//! Сон/резюме хоста покрывается тем же циклом.
//!
//! Контракт конкурентности: runtime-карта живёт под одним мьютексом,
//! лок удерживается только на коротких участках без `await`; долгие
//! операции (соединение с агентом, `Up` с handshake туннеля) выполняются
//! без лока, а результат докладывается вторым коротким локом. Маркер
//! `starting` несёт номер поколения: если за время старта пришёл `stop`
//! (запись вынута) или произошёл перезапуск (запись заменена чужим
//! поколением), сделанное полностью разбирается.

use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener as StdTcpListener};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use bottle_core::ipc::{BottleState, CliReply, RuntimeState, VpnCredentials};
use bottle_core::profile::{BottleKind, BottleProfile, TunnelProtocol, VpnConfig};
use bottle_core::protocol::{
    err, AgentReply, AgentRequest, BottleStatusInfo, ForwardPort, OtpCode, UpArgs,
};
use relay_lib::forward::{serve_forward, TargetAddr};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, Mutex, RwLock};
use tokio::task::JoinSet;

use crate::appliance::{
    ensure_appliance, ApplianceHandle, DistributionWsl, WslRunner, NGATE_DISTRIBUTION,
};
use crate::error::DaemonError;
use crate::host_manager::{HostManager, HostParts, HostTiming};
use crate::paths::atomic_write;
use crate::registry::SharedRegistry;

/// Нижняя граница диапазона автоподбора портов (dynamic, RFC 6335).
pub const PORT_DYNAMIC_MIN: u16 = 49152;
/// Верхняя граница диапазона автоподбора портов.
pub const PORT_DYNAMIC_MAX: u16 = 65535;
/// Портов перебирается, прежде чем сдаться (прямой bind конкретных
/// номеров диапазона, со случайного старта).
const PORT_DYNAMIC_ATTEMPTS: usize = 1000;
/// Сколько [`RealAgentConnect`] ждёт соединения с агентом после wake
/// (агент стартует при первом обращении к VM; спека §4.3 — ≤30 с).
pub const AGENT_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// Период health-цикла демона (T11, спека §9): поллинг агента, живость
/// host-интерфейсов, разбор смертей relay-задач.
pub const HEALTH_CHECK_PERIOD: Duration = Duration::from_secs(10);
/// Имя файла персистентного поколения в корне данных демона.
const GENERATION_SEED_FILE: &str = "generation-seed";
/// Число бит счётчика стартов в младшей части instance-поколения
/// (рулинг T11: `instance = (seed << 20) | counter`, counter < 2^20).
const INSTANCE_COUNTER_BITS: u32 = 20;
/// Пользовательский ввод не должен держать незавершённый Up бесконечно.
const OTP_RESPONSE_TIMEOUT: Duration = Duration::from_secs(120);
/// Повторные challenge у работающего OpenVPN проверяются чаще периода TOTP.
const OTP_POLL_PERIOD: Duration = Duration::from_secs(1);

/// Коррелированный ответ GUI на один фактический challenge.
type PendingOtpSender = tokio::sync::oneshot::Sender<Option<OtpCode>>;

/// Challenge остаётся зарегистрированным и после ответа GUI, пока ответ
/// не передан агенту: poll не должен создать второй обработчик того же id.
struct PendingOtp {
    prompt: String,
    /// `None` — GUI уже ответил либо ожидание прервано, ответ передаётся.
    response: Option<PendingOtpSender>,
}

/// Точка подключения к агенту аплаенса; инъекция для тестов.
///
/// Каждая операция жизненного цикла (`start`/`stop`) открывает своё
/// соединение: `connect` дешёвый (пока жива хоть одна бутылка, VM не
/// гаснет), агент обслуживает последовательных клиентов. Health-цикл
/// (T11) опрашивает живость через [`AgentConnect::alive`] тем же
/// способом — контрольное соединение с `Status`.
#[async_trait]
pub trait AgentConnect: Send + Sync {
    /// Устанавливает соединение с агентом (handshake включён).
    async fn connect(&self) -> Result<ApplianceHandle, DaemonError>;

    /// Соединение с appliance, необходимым конкретному протоколу. По
    /// умолчанию все протоколы используют основной — так тестовые и
    /// альтернативные backend'ы не обязаны знать о выделенном NGate VM.
    async fn connect_for(&self, _protocol: TunnelProtocol) -> Result<ApplianceHandle, DaemonError> {
        self.connect().await
    }

    /// Жив ли агент: контрольное соединение и опрос `Status` без id.
    /// Используется health-циклом (T11, спека §9); `false` — умер или
    /// недоступен (WSL выключен, сон хоста, рестарт VM).
    async fn alive(&self) -> bool;

    /// Health-проба appliance конкретного протокола.
    async fn alive_for(&self, _protocol: TunnelProtocol) -> bool {
        self.alive().await
    }

    /// Аварийно завершает appliance после неподтверждённого `Down`.
    /// Используется только при shutdown всего демона: это гарантированно
    /// убивает оставшийся VPN-процесс, даже если control-канал уже не работает.
    async fn terminate_for(&self, _protocol: TunnelProtocol) -> Result<(), DaemonError> {
        Ok(())
    }

    /// Состояния туннелей отдельно от доступности самого appliance.
    async fn tunnel_states_for(
        &self,
        protocol: TunnelProtocol,
    ) -> Result<Vec<BottleStatusInfo>, DaemonError> {
        self.connect_for(protocol).await?.tunnel_states().await
    }
}

/// Продакшн-подключение: [`ensure_appliance`] — импорт дистрибутива,
/// провижининг токена, wake и handshake — при каждом соединении.
pub struct RealAgentConnect {
    /// Исполнитель команд WSL (`wsl.exe`).
    wsl: Arc<dyn WslRunner>,
    /// Корень данных демона (здесь лежит токен аплаенса).
    data_root: PathBuf,
    /// Тарболл rootfs для `wsl --import` свежей установки.
    rootfs_tar: PathBuf,
    /// Отдельный Debian rootfs с официальными пакетами NGate/CSP.
    ngate_rootfs_tar: PathBuf,
    /// Таймаут соединения с агентом.
    connect_timeout: Duration,
}

impl RealAgentConnect {
    /// Собирает подключение из исполнителя WSL и путей.
    pub fn new(
        wsl: Arc<dyn WslRunner>,
        data_root: PathBuf,
        rootfs_tar: PathBuf,
        connect_timeout: Duration,
    ) -> Self {
        let ngate_rootfs_tar = rootfs_tar.with_file_name("pogrebok-ngate-rootfs.tar.gz");
        Self {
            wsl,
            data_root,
            rootfs_tar,
            ngate_rootfs_tar,
            connect_timeout,
        }
    }

    async fn connect_ngate(&self) -> Result<ApplianceHandle, DaemonError> {
        if !self.ngate_rootfs_tar.is_file() {
            return Err(DaemonError::Appliance(format!(
                "NGate appliance не найден: {}. Соберите его из официальных пакетов \
                 КриптоПро CSP и cprongate-console (appliance/build-ngate-rootfs.sh)",
                self.ngate_rootfs_tar.display()
            )));
        }
        let data_root = self.data_root.join("ngate-appliance");
        crate::paths::open_data_dir(&data_root)?;
        let wsl = DistributionWsl::new(Arc::clone(&self.wsl), NGATE_DISTRIBUTION);
        ensure_appliance(
            &wsl,
            &data_root,
            &self.ngate_rootfs_tar,
            self.connect_timeout,
        )
        .await
    }
}

#[async_trait]
impl AgentConnect for RealAgentConnect {
    async fn connect(&self) -> Result<ApplianceHandle, DaemonError> {
        ensure_appliance(
            self.wsl.as_ref(),
            &self.data_root,
            &self.rootfs_tar,
            self.connect_timeout,
        )
        .await
    }

    async fn connect_for(&self, protocol: TunnelProtocol) -> Result<ApplianceHandle, DaemonError> {
        if protocol == TunnelProtocol::Ngate {
            self.connect_ngate().await
        } else {
            self.connect().await
        }
    }

    async fn alive(&self) -> bool {
        self.alive_for(TunnelProtocol::WireGuard).await
    }

    async fn alive_for(&self, protocol: TunnelProtocol) -> bool {
        match self.connect_for(protocol).await {
            Ok(mut handle) => handle.alive().await,
            Err(error) => {
                tracing::debug!(%error, ?protocol, "health-проба агента не удалась");
                false
            }
        }
    }

    async fn terminate_for(&self, protocol: TunnelProtocol) -> Result<(), DaemonError> {
        let distribution = if protocol == TunnelProtocol::Ngate {
            NGATE_DISTRIBUTION
        } else {
            crate::appliance::DISTRIBUTION
        };
        self.wsl
            .run(&["--terminate", distribution], None)
            .await
            .map(|_| ())
            .map_err(|error| {
                DaemonError::Appliance(format!(
                    "не удалось аварийно завершить appliance {distribution}: {error}"
                ))
            })
    }
}

/// Текущее время в unix-миллисекундах (источник значения generation-seed).
fn unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Вычисляет seed очередного запуска демона: текущее время; если файл
/// уже содержит не меньшее значение (два запуска в одну миллисекунду,
/// часы ушли назад) — увеличить. Любые два запуска получают разные
/// seed, значит их instance-диапазоны `(seed << 20)..(seed+1 << 20)`
/// не пересекаются.
fn next_seed(previous: Option<u64>, now_ms: u64) -> u64 {
    match previous {
        Some(prev) if prev >= now_ms => prev + 1,
        _ => now_ms,
    }
}

/// Читает/обновляет файл поколения `<data>/generation-seed` и возвращает
/// seed этого запуска (T11: персистентные поколения). Файл создаётся при
/// первом старте с текущим временем; каждый следующий старт продвигает
/// значение (см. [`next_seed`]); битое содержимое перезаписывается.
fn advance_generation_seed(data_root: &Path) -> io::Result<u64> {
    let path = data_root.join(GENERATION_SEED_FILE);
    let previous = std::fs::read_to_string(&path)
        .ok()
        .and_then(|text| text.trim().parse::<u64>().ok());
    let seed = next_seed(previous, unix_ms());
    atomic_write(&path, seed.to_string().as_bytes())?;
    Ok(seed)
}

/// Тайминги живучести (T11): паузы переподключения к аплаенсу после
/// неудачных health-проб; период задаётся отдельно при спавне цикла
/// (продакшн — [`HEALTH_CHECK_PERIOD`], тесты сжимают).
#[derive(Debug, Clone)]
pub struct ResilienceTiming {
    /// Паузы между попытками reconnect: берётся элемент с индексом
    /// попытки, за пределами списка — последняя (5с/15с/60с/60с…,
    /// бесконечно).
    pub reconnect_backoff: Vec<Duration>,
    /// Паузы между повторными stop/start одной бутылки после смерти туннеля.
    /// Первое восстановление немедленное; задержка применяется только к
    /// следующим попыткам, чтобы постоянный сбой не создавал быстрый цикл.
    pub tunnel_restart_backoff: Vec<Duration>,
}

impl Default for ResilienceTiming {
    fn default() -> Self {
        Self {
            reconnect_backoff: vec![
                Duration::from_secs(5),
                Duration::from_secs(15),
                Duration::from_secs(60),
            ],
            tunnel_restart_backoff: vec![
                Duration::from_secs(15),
                Duration::from_secs(30),
                Duration::from_secs(60),
            ],
        }
    }
}

impl ResilienceTiming {
    /// Пауза перед повторной пробой после `attempt`-й неудачи подряд
    /// (счёт с нуля); за пределами списка — 60 с.
    fn backoff(&self, attempt: u32) -> Duration {
        self.reconnect_backoff
            .get(attempt as usize)
            .copied()
            .unwrap_or(Duration::from_secs(60))
    }

    /// Пауза перед следующим автоматическим restart туннеля.
    fn tunnel_backoff(&self, attempt: u32) -> Duration {
        self.tunnel_restart_backoff
            .get(attempt as usize)
            .copied()
            .unwrap_or(Duration::from_secs(60))
    }
}

/// Счётчик и расписание автоматических restart одной бутылки.
#[derive(Debug, Default)]
struct TunnelRecovery {
    attempts: u32,
    next_attempt: Option<tokio::time::Instant>,
    /// Последовательные ответы `down`; одиночный сбой чтения data-plane
    /// ещё не является подтверждённой смертью работающего туннеля.
    failed_probes: u8,
}

/// Результат раздельной пробы активных appliance.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ApplianceHealth {
    /// `None`: активных Main-бутылок нет и проба не требовалась.
    main: Option<bool>,
    /// `None`: активных NGate-бутылок нет и проба не требовалась.
    ngate: Option<bool>,
}

impl ApplianceHealth {
    fn all_alive(self) -> bool {
        self.main != Some(false) && self.ngate != Some(false)
    }
}

/// Состояние health-цикла одного менеджера (T11).
#[derive(Debug)]
struct HealthState {
    /// Агент отвечал на последней пробе. Переход `true → false`
    /// деградирует env-бутылки, `false → true` — восстанавливает.
    agent_up: bool,
    /// Число неудачных проб подряд (индекс бэкоффа reconnect).
    attempts: u32,
    /// Когда разрешена следующая проба после неудач (бэкофф).
    next_attempt: Option<tokio::time::Instant>,
    /// Id бутылок, чьё восстановление (stop → start) выполняется
    /// прямо сейчас: no-op stop пользователя в этом окне — команда
    /// «не поднимай обратно» (рулинг M3-бэклога).
    restoring: std::collections::HashSet<String>,
    /// Id, остановленные пользователем во время восстановления:
    /// restore_after_recovery видит флаг между своим stop и start и
    /// пропускает пере-подъём.
    user_abort: std::collections::HashSet<String>,
    /// Независимые расписания restart: сбой одной бутылки не задерживает
    /// остальные и не меняет backoff reconnect всего appliance.
    tunnel_recoveries: HashMap<String, TunnelRecovery>,
}

impl Default for HealthState {
    fn default() -> Self {
        Self {
            agent_up: true,
            attempts: 0,
            next_attempt: None,
            restoring: std::collections::HashSet::default(),
            user_abort: std::collections::HashSet::default(),
            tunnel_recoveries: HashMap::new(),
        }
    }
}

/// Смерть relay-задачи бутылки (T11, п.3): задача завершилась ошибкой,
/// а не по остановке — туннель жив, бутылка помечается `Degraded`.
pub(crate) struct RelayDeath {
    /// Бутылка, чей релей умер.
    pub id: String,
    /// Причина (ошибка акцепт-цикла релея с портом).
    pub reason: String,
}

/// Будущее одного сервера релея (см. [`RelayServe`]).
type ServeFuture = Pin<Box<dyn Future<Output = io::Result<()>> + Send>>;

/// Сервер одного релея env-бутылки `127.0.0.1:port → vm_ip:port`;
/// продакшн — [`serve_forward`], тест смерти relay-задачи (T11, п.3)
/// подменяет немедленно падающим сервером.
pub(crate) type RelayServe = Arc<dyn Fn(TcpListener, TargetAddr) -> ServeFuture + Send + Sync>;

/// Продакшн-сервер релея: [`serve_forward`] без обёрток.
fn real_relay_serve() -> RelayServe {
    Arc::new(|listener, target| Box::pin(serve_forward(listener, target)))
}

/// Зарезервированные слушатели бутылки на `127.0.0.1` (резерв = сам
/// слушатель: порт занят, пока слушатель жив).
///
/// Резерв хранится std-слушателями в неблокирующем режиме: задача
/// проброса получает исходный слушатель и оборачивает его в tokio через
/// `from_std`; здесь остаётся неpolling-дубликат `try_clone` для хранения
/// адреса и удержания резерва. Так accept надёжно работает и на Windows.
pub struct HostListeners {
    /// Слушатель SOCKS5; порт — из `local_addr`.
    pub socks5: StdTcpListener,
    /// Слушатели пробросов со своими спецификациями (порт + цель).
    pub forwards: Vec<(ForwardPort, StdTcpListener)>,
}

impl HostListeners {
    /// Порт слушателя SOCKS5.
    pub fn socks5_port(&self) -> Result<u16, String> {
        self.socks5
            .local_addr()
            .map(|addr| addr.port())
            .map_err(|e| format!("порт слушателя SOCKS5 недоступен: {e}"))
    }

    /// Спецификации пробросов для `UpArgs`/`RuntimeState`
    /// (переиспользуются host-менеджером).
    pub(crate) fn forward_specs(&self) -> Vec<ForwardPort> {
        self.forwards.iter().map(|(spec, _)| spec.clone()).collect()
    }
}

/// Рантайм одной бутылки в карте менеджера.
pub struct Runtime {
    /// Текущее состояние.
    pub state: BottleState,
    /// Поколение маркера `starting`, создавшего запись. `stop` вынимает
    /// запись целиком, повторный `start` вставляет новую с новым номером —
    /// фаза 3 старта признаёт результат своим, только если поколение
    /// записи совпадает (гонка stop → restart, см. [`BottleManager::start`]).
    pub generation: u64,
    /// Деградирована health-циклом из-за смерти агента (не локальной
    /// смерти релея): такие бутылки пере-поднимаются после воскрешения
    /// агента (T11).
    pub health_degraded: bool,
    /// Зарезервированные слушатели; `None` после teardown — порты
    /// освобождены (бутылка `failed`, но видна в `status` с причиной).
    pub listeners: Option<HostListeners>,
    /// Задачи `serve_forward`; гасятся при `stop`.
    pub tasks: JoinSet<()>,
}

/// Результат успешного провижининга (фаза без лока в `start`).
struct Provisioned {
    listeners: HostListeners,
    tasks: JoinSet<()>,
}

/// Менеджер бутылок: старт/стоп/статус env- и host-бутылок (спека §7.1/§7.2).
pub struct BottleManager {
    /// Реестр профилей (0.3): единственный источник профилей, текстов
    /// конфигов и кредов — память, наполняется SyncProfiles от GUI.
    registry: SharedRegistry,
    /// Корень данных демона (файл поколения `generation-seed`; профили
    /// здесь больше не живут).
    data_root: PathBuf,
    /// Подключение к агенту аплаенса.
    connect: Arc<dyn AgentConnect>,
    /// Менеджер host-бутылок (маршрутизация по `kind`, спека §7.2);
    /// `Arc` — фоновый цикл DNS-перепроверки держит его после старта.
    host: Arc<HostManager>,
    /// Живые (и упавшие с ошибкой) бутылки по id.
    runtime: Mutex<HashMap<String, Runtime>>,
    /// Общий барьер запуска и shutdown. Обычные старты держат read-доступ
    /// и могут идти параллельно; shutdown сначала запрещает новые старты,
    /// затем через write-доступ ждёт завершения уже начатых.
    lifecycle: RwLock<()>,
    /// Финальная остановка необратима для этого экземпляра менеджера.
    shutting_down: AtomicBool,
    /// Счётчик поколений маркеров `starting` в пределах запуска —
    /// младшие биты instance (см. [`Runtime::generation`]).
    generations: AtomicU64,
    /// Seed запуска из `generation-seed` — старшие биты instance.
    boot_seed: u64,
    /// Тайминги живучести (бэкофф reconnect).
    resilience: ResilienceTiming,
    /// Состояние health-цикла.
    health: Mutex<HealthState>,
    /// Версии апплайенсов из последних успешных handshake по целям;
    /// NGate не перезаписывает версию основного appliance.
    appliance_versions: Mutex<HashMap<bottle_core::ipc::ApplianceTarget, String>>,
    /// Сервер одного релея (инъекция для теста смерти задачи).
    relay_serve: RelayServe,
    /// Канал смертей relay-задач env-бутылок (дренируется health-циклом).
    relay_tx: mpsc::UnboundedSender<RelayDeath>,
    relay_rx: Mutex<mpsc::UnboundedReceiver<RelayDeath>>,
    /// Ожидающие ответы GUI; ключ предотвращает смешивание повторных кодов.
    pending_otp: Mutex<HashMap<(String, u64), PendingOtp>>,
    /// Фаннел событийного журнала (спека §6): bottle.up/bottle.failed
    /// уходят в файл и подписчикам. `None` — тесты без шины.
    events: Option<(
        tokio::sync::broadcast::Sender<bottle_core::ipc::DaemonEvent>,
        crate::logging::SharedEventLog,
    )>,
}

impl BottleManager {
    /// Событие событийного журнала (безопасный no-op без шины).
    pub(crate) fn emit_event(&self, code: &str, ctx: serde_json::Map<String, serde_json::Value>) {
        if let Some((events, log)) = &self.events {
            crate::logging::emit(events, log, bottle_core::events::Src::Daemon, code, ctx);
        }
    }

    /// Push-снимок состояния для сетки GUI (отдельно от событий журнала).
    fn emit_runtime(&self, state: RuntimeState) {
        if let Some((events, _)) = &self.events {
            let _ = events.send(bottle_core::ipc::DaemonEvent::state_changed(state));
        }
    }

    /// Публикует текущее состояние одной бутылки после перехода.
    async fn emit_status(&self, id: &str) {
        if let Some(state) = self.status().await.into_iter().find(|s| s.id == id) {
            self.emit_runtime(state);
        }
    }

    /// Передаёт код только ожидающему challenge с тем же id и request_id.
    pub async fn submit_otp(&self, id: &str, request_id: u64, code: OtpCode) -> Result<(), String> {
        validate_otp(code.expose())?;
        let sender = self
            .pending_otp
            .lock()
            .await
            .get_mut(&(id.to_string(), request_id))
            .and_then(|pending| pending.response.take())
            .ok_or_else(|| "запрос одноразового кода уже закрыт или заменён новым".to_string())?;
        sender
            .send(Some(code))
            .map_err(|_| "ожидание одноразового кода уже завершено".to_string())
    }

    pub async fn cancel_otp(&self, id: &str, request_id: u64) -> Result<(), String> {
        let sender = self
            .pending_otp
            .lock()
            .await
            .get_mut(&(id.to_string(), request_id))
            .and_then(|pending| pending.response.take())
            .ok_or_else(|| "запрос одноразового кода уже закрыт или заменён новым".to_string())?;
        sender
            .send(None)
            .map_err(|_| "ожидание одноразового кода уже завершено".to_string())
    }

    /// Регистрирует вопрос до запуска фонового ожидания. Сама запись живёт
    /// до подтверждения передачи ответа агенту, а не только до ответа GUI.
    async fn register_otp(
        &self,
        id: &str,
        request_id: u64,
        prompt: String,
    ) -> Result<tokio::sync::oneshot::Receiver<Option<OtpCode>>, String> {
        let key = (id.to_string(), request_id);
        let (tx, rx) = tokio::sync::oneshot::channel();
        {
            let mut pending = self.pending_otp.lock().await;
            if pending.contains_key(&key) {
                return Err("такой запрос одноразового кода уже показан".to_string());
            }
            pending.insert(
                key,
                PendingOtp {
                    prompt: prompt.clone(),
                    response: Some(tx),
                },
            );
        }
        if let Some((events, _)) = &self.events {
            let _ = events.send(bottle_core::ipc::DaemonEvent::OtpRequested {
                id: id.to_string(),
                request_id,
                prompt,
            });
        }
        Ok(rx)
    }

    /// Ждёт ответ GUI; регистрация challenge сохраняется до `finish_otp`.
    async fn wait_otp(
        &self,
        id: &str,
        request_id: u64,
        rx: tokio::sync::oneshot::Receiver<Option<OtpCode>>,
    ) -> Result<OtpCode, String> {
        let response = tokio::time::timeout(OTP_RESPONSE_TIMEOUT, rx).await;
        // После таймаута или разрыва канала поздний GUI-ответ не принимаем.
        if let Some(pending) = self
            .pending_otp
            .lock()
            .await
            .get_mut(&(id.to_string(), request_id))
        {
            let _ = pending.response.take();
        }
        match response {
            Ok(Ok(Some(code))) => Ok(code),
            Ok(Ok(None)) => Err("ввод одноразового кода отменён".to_string()),
            Ok(Err(_)) => Err("ожидание одноразового кода прервано".to_string()),
            Err(_) => Err("время ожидания одноразового кода истекло".to_string()),
        }
    }

    /// Публикует фактический вопрос клиента и ждёт ответ без хранения кода.
    async fn await_otp(
        &self,
        id: &str,
        request_id: u64,
        prompt: String,
    ) -> Result<OtpCode, String> {
        let rx = self.register_otp(id, request_id, prompt).await?;
        self.wait_otp(id, request_id, rx).await
    }

    /// Завершает in-flight состояние только после попытки передать ответ агенту.
    async fn finish_otp(&self, id: &str, request_id: u64) {
        let finished = self
            .pending_otp
            .lock()
            .await
            .remove(&(id.to_string(), request_id))
            .is_some();
        if !finished {
            return;
        }
        if let Some((events, _)) = &self.events {
            let _ = events.send(bottle_core::ipc::DaemonEvent::OtpResolved {
                id: id.to_string(),
                request_id,
            });
        }
    }

    /// Активные вопросы для новой GUI-подписки. Уже отвеченные, но ещё
    /// передающиеся агенту challenge не показываем повторно.
    pub(crate) async fn otp_snapshot(&self) -> Vec<bottle_core::ipc::DaemonEvent> {
        let pending = self.pending_otp.lock().await;
        let mut requests: Vec<_> = pending
            .iter()
            .filter(|(_, pending)| pending.response.is_some())
            .map(|((id, request_id), pending)| (id.clone(), *request_id, pending.prompt.clone()))
            .collect();
        drop(pending);
        requests.sort_by(|a, b| (&a.0, a.1).cmp(&(&b.0, b.1)));
        requests
            .into_iter()
            .map(
                |(id, request_id, prompt)| bottle_core::ipc::DaemonEvent::OtpRequested {
                    id,
                    request_id,
                    prompt,
                },
            )
            .collect()
    }

    /// Подключает фаннел событийного журнала (шина демона + файл).
    pub fn with_event_sink(
        mut self,
        events: tokio::sync::broadcast::Sender<bottle_core::ipc::DaemonEvent>,
        log: crate::logging::SharedEventLog,
    ) -> Self {
        Arc::get_mut(&mut self.host)
            .expect("host-менеджер ещё не клонирован до подключения событий")
            .set_event_sink(events.clone());
        self.events = Some((events, log));
        self
    }

    /// Создаёт менеджера над реестром и подключением; host-часть —
    /// продакшн-инъекции ([`crate::host_manager::HostParts::real`]).
    pub fn new(
        registry: SharedRegistry,
        data_root: PathBuf,
        connect: Arc<dyn AgentConnect>,
    ) -> Self {
        Self::new_with_host(
            registry,
            data_root,
            connect,
            HostManager::new(HostParts::real(), HostTiming::default()),
        )
    }

    /// Создаёт менеджера с явно переданным host-менеджером (инъекция
    /// для тестов и dev-сборок).
    pub fn new_with_host(
        registry: SharedRegistry,
        data_root: PathBuf,
        connect: Arc<dyn AgentConnect>,
        host: HostManager,
    ) -> Self {
        let boot_seed = advance_generation_seed(&data_root).unwrap_or_else(|error| {
            tracing::warn!(
                %error,
                "не удалось обновить файл поколения: instance без персистентности между запусками"
            );
            unix_ms()
        });
        let (relay_tx, relay_rx) = mpsc::unbounded_channel();
        Self {
            registry,
            data_root,
            connect,
            host: Arc::new(host),
            runtime: Mutex::new(HashMap::new()),
            lifecycle: RwLock::new(()),
            shutting_down: AtomicBool::new(false),
            generations: AtomicU64::new(0),
            boot_seed,
            resilience: ResilienceTiming::default(),
            health: Mutex::new(HealthState::default()),
            appliance_versions: Mutex::new(HashMap::new()),
            relay_serve: real_relay_serve(),
            relay_tx,
            relay_rx: Mutex::new(relay_rx),
            pending_otp: Mutex::new(HashMap::new()),
            events: None,
        }
    }

    /// Переопределяет тайминги живучести (тесты сжимают бэкофф).
    pub fn with_resilience_timing(mut self, timing: ResilienceTiming) -> Self {
        self.resilience = timing;
        self
    }

    /// Корень данных демона (файл поколения, событийный лог — Task 7).
    #[allow(dead_code)] // задействуется событийным логом (спека §6)
    pub fn data_root(&self) -> &Path {
        &self.data_root
    }

    /// Переопределяет сервер одного релея (тест смерти relay-задачи,
    /// T11 п.3: немедленно падающий сервер вместо `serve_forward`).
    pub fn with_relay_serve(mut self, serve: RelayServe) -> Self {
        self.relay_serve = serve;
        self
    }

    /// Запускает фоновый цикл DNS-перепроверки host-бутылок (T10,
    /// спека §7.2 шаг 5): каждые 30 с активые endpoint'ы re-resolve'ятся,
    /// новые адреса получают маршруты. Задача завершается отменой
    /// `shutdown` (вместе с демоном).
    pub fn spawn_host_dns_recheck(&self, shutdown: tokio_util::sync::CancellationToken) {
        let host = Arc::clone(&self.host);
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(crate::host_manager::DNS_RECHECK_STEP);
            // Долгий проход (несколько PS-запросов) не должен собирать
            // очередь пропущенных тиков — следующий через полный шаг.
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    _ = shutdown.cancelled() => {
                        tracing::info!("цикл DNS-перепроверки остановлен вместе с демоном");
                        break;
                    }
                    _ = ticker.tick() => host.recheck_dns().await,
                }
            }
        });
    }

    /// Запускает фоновый цикл живучести (T11, спека §9): каждый период —
    /// [`BottleManager::health_pass`]. Живёт до отмены `shutdown`
    /// (вместе с демоном); сон/резюме хоста покрывается этим же циклом
    /// (первая проба после пробуждения замечает смерть агента).
    pub fn spawn_health_loop(
        self: &Arc<Self>,
        shutdown: tokio_util::sync::CancellationToken,
        period: Duration,
    ) {
        let manager = Arc::clone(self);
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(period);
            // Долгий проход (reconnect, восстановление бутылок) не должен
            // собирать очередь пропущенных тиков.
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    _ = shutdown.cancelled() => {
                        tracing::info!("health-цикл остановлен вместе с демоном");
                        break;
                    }
                    _ = ticker.tick() => manager.health_pass().await,
                }
            }
        });
    }

    /// Короткие PollOtp не удерживают control-соединение агента. После
    /// обнаружения повторного challenge отдельная задача ждёт GUI.
    pub fn spawn_otp_loop(self: &Arc<Self>, shutdown: tokio_util::sync::CancellationToken) {
        let manager = Arc::clone(self);
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(OTP_POLL_PERIOD);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    () = shutdown.cancelled() => break,
                    _ = ticker.tick() => manager.poll_running_otp().await,
                }
            }
        });
    }

    async fn poll_running_otp(self: &Arc<Self>) {
        let active: Vec<String> = {
            let runtime = self.runtime.lock().await;
            runtime
                .iter()
                .filter(|(_, entry)| matches!(entry.state, BottleState::Up))
                .map(|(id, _)| id.clone())
                .collect()
        };
        let candidates: Vec<(String, TunnelProtocol)> = {
            let registry = self.registry.read().expect("реестр профилей");
            active
                .into_iter()
                .filter_map(|id| {
                    registry.get(&id).and_then(|full| match full.profile.vpn {
                        VpnConfig::Env {
                            protocol,
                            otp: true,
                            ..
                        } => Some((id, protocol)),
                        _ => None,
                    })
                })
                .collect()
        };
        for (id, protocol) in candidates {
            let Ok(mut handle) = self.connect.connect_for(protocol).await else {
                continue;
            };
            let Ok(AgentReply::OtpRequested {
                request_id, prompt, ..
            }) = handle.send(AgentRequest::PollOtp { id: id.clone() }).await
            else {
                continue;
            };
            // Регистрация выполняется до spawn: следующий poll уже видит
            // challenge, даже если новая задача ещё не была запланирована.
            let Ok(rx) = self.register_otp(&id, request_id, prompt).await else {
                continue;
            };
            let manager = Arc::clone(self);
            tokio::spawn(async move {
                match manager.wait_otp(&id, request_id, rx).await {
                    Ok(code) => {
                        let sent = match manager.connect.connect_for(protocol).await {
                            Ok(mut handle) => {
                                handle
                                    .send(AgentRequest::SubmitOtp {
                                        id: id.clone(),
                                        request_id,
                                        code,
                                    })
                                    .await
                            }
                            Err(error) => Err(error),
                        };
                        if let Err(error) = sent {
                            tracing::warn!(%error, "не удалось передать ответ на повторный challenge");
                        }
                        manager.finish_otp(&id, request_id).await;
                    }
                    Err(_) => {
                        // У активного OpenVPN отмена challenge завершает его
                        // management-адаптер. Полный Stop синхронно разбирает
                        // туннель, runtime и локальные слушатели.
                        if let Err(error) = manager.stop(&id).await {
                            tracing::warn!(%error, "не удалось остановить бутылку после отмены OTP");
                        }
                        manager.finish_otp(&id, request_id).await;
                    }
                }
            });
        }
    }

    /// Проверяет только те appliance, где есть активные бутылки. Результаты
    /// сохраняются раздельно: недоступность NGate не должна деградировать Main.
    async fn probe_active_appliances(&self) -> ApplianceHealth {
        let active_ids: Vec<String> = {
            let runtime = self.runtime.lock().await;
            runtime
                .iter()
                .filter(|(_, entry)| is_active(&entry.state))
                .map(|(id, _)| id.clone())
                .collect()
        };
        let (main_needed, ngate_needed) = {
            let registry = self.registry.read().expect("реестр профилей");
            let mut main_needed = false;
            let mut ngate_needed = false;
            for id in active_ids {
                let protocol = registry.get(&id).and_then(|full| match full.profile.vpn {
                    VpnConfig::Env { protocol, .. } => Some(protocol),
                    VpnConfig::Host { .. } => None,
                });
                if protocol == Some(TunnelProtocol::Ngate) {
                    ngate_needed = true;
                } else {
                    main_needed = true;
                }
            }
            (main_needed, ngate_needed)
        };
        let main = if main_needed {
            Some(self.connect.alive_for(TunnelProtocol::WireGuard).await)
        } else {
            None
        };
        let ngate = if ngate_needed {
            Some(self.connect.alive_for(TunnelProtocol::Ngate).await)
        } else {
            None
        };
        ApplianceHealth { main, ngate }
    }

    /// Один проход цикла живучести (T11, спека §9):
    ///
    /// 1. Смерти relay-задач env- и host-бутылок → `Degraded{причина}`
    ///    (туннель жив, задача — нет; остановка сюда не попадает —
    ///    задачи гасятся abort'ом).
    /// 2. Host-бутылки: живость их интерфейса (рулинг префлайта — не
    ///    слепой stop по агенту); умерший интерфейс → полный host-stop
    ///    путь + метка `stopped`.
    /// 3. Агент: проба [`AgentConnect::alive`]; смерть → env-бутылки
    ///    `Degraded` (локальная метка, слушатели не трогаем — WSL лежит),
    ///    повторные пробы по бэкоффу; воскрешение → пере-подъём всех
    ///    бутылок, деградированных по здоровью.
    pub async fn health_pass(&self) {
        // Весь health-проход сериализован со shutdown: восстановление не
        // может вклиниться между stop_all и завершением процесса.
        let _lifecycle_guard = self.lifecycle.read().await;
        if self.shutting_down.load(Ordering::SeqCst) {
            return;
        }
        self.collect_relay_deaths().await;
        self.host.collect_relay_deaths().await;
        self.host.check_iface_alive().await;

        // Нет активных env-бутылок — проба агента не нужна: VM может
        // спать, восстанавливать некого, а alive-проба — это запуск
        // wsl.exe каждые HEALTH_CHECK_PERIOD вечно (T11-концерн,
        // M3-бэклог). Первый start разбудит аплаенс сам.
        let (has_active_env, has_starting_env) = {
            let runtime = self.runtime.lock().await;
            (
                runtime.values().any(|entry| is_active(&entry.state)),
                runtime
                    .values()
                    .any(|entry| matches!(entry.state, BottleState::Starting)),
            )
        };
        // Up может ждать VPN до 60 секунд. Проба через тот же синхронный
        // connector в этот момент не доказывает смерть appliance: она лишь
        // ждёт завершения Up и по тайм-ауту ошибочно деградирует соседние
        // бутылки. Следующий health-период после завершения запуска всё проверит.
        if has_starting_env {
            return;
        }
        if !has_active_env {
            return;
        }

        let mut health = self.health.lock().await;
        // Бэкофф: пока аплаенс мёртв, пробы идут не чаще расписания.
        if !health.agent_up
            && health
                .next_attempt
                .is_some_and(|at| tokio::time::Instant::now() < at)
        {
            return;
        }
        let appliances = self.probe_active_appliances().await;
        let agent_alive = appliances.all_alive();
        let restore_agent = agent_alive && !health.agent_up;
        let first_failure = !agent_alive && health.agent_up;
        let mut backoff = None;
        if agent_alive {
            if restore_agent {
                health.agent_up = true;
                health.attempts = 0;
                health.next_attempt = None;
            }
        } else {
            health.agent_up = false;
            let delay = self.resilience.backoff(health.attempts);
            health.attempts += 1;
            health.next_attempt = Some(tokio::time::Instant::now() + delay);
            backoff = Some(delay);
        }
        // Восстановление само пользуется health.restoring/user_abort:
        // блокировку нельзя удерживать через эти await.
        drop(health);
        if restore_agent {
            tracing::info!("агент аплаенса снова отвечает: восстановление env-бутылок");
            self.restore_after_recovery().await;
        }
        if first_failure {
            tracing::warn!(
                ?backoff,
                "агент аплаенса не отвечает: env-бутылки деградированы, повторная проба по бэкоффу"
            );
        }
        if !agent_alive {
            self.degrade_env_bottles(appliances).await;
            // Цели восстанавливаются независимо: вернувшийся NGate можно
            // принять или перезапустить, даже пока Main всё ещё недоступен.
            // Для недоступной цели Status вернёт ошибку и restart отложится.
            self.restore_after_recovery().await;
        }
        if appliances.main == Some(true) || appliances.ngate == Some(true) {
            // Сбой одной VM не отключает наблюдение и восстановление туннелей
            // в другой, исправной VM.
            self.recover_dead_tunnels().await;
        }
    }

    /// Отдельно обнаруживает завершившиеся VPN-процессы. Доступность агента
    /// здесь уже подтверждена, поэтому `down` — состояние туннеля, а не VM.
    async fn recover_dead_tunnels(&self) {
        let candidates: Vec<(String, TunnelProtocol)> = {
            let runtime = self.runtime.lock().await;
            let registry = self.registry.read().expect("реестр профилей");
            runtime
                .iter()
                .filter(|(_, entry)| {
                    !entry.health_degraded
                        && matches!(entry.state, BottleState::Up | BottleState::Degraded { .. })
                })
                .filter_map(|(id, _)| {
                    registry.get(id).and_then(|full| match full.profile.vpn {
                        VpnConfig::Env { protocol, .. } => Some((id.clone(), protocol)),
                        VpnConfig::Host { .. } => None,
                    })
                })
                .collect()
        };
        let main_needed = candidates
            .iter()
            .any(|(_, protocol)| *protocol != TunnelProtocol::Ngate);
        let ngate_needed = candidates
            .iter()
            .any(|(_, protocol)| *protocol == TunnelProtocol::Ngate);
        let mut dead = Vec::new();
        let mut alive = Vec::new();
        for (needed, protocol) in [
            (main_needed, TunnelProtocol::WireGuard),
            (ngate_needed, TunnelProtocol::Ngate),
        ] {
            if !needed {
                continue;
            }
            match self.connect.tunnel_states_for(protocol).await {
                Ok(states) => {
                    for status in states {
                        if status.state == "up" {
                            alive.push(status.id);
                        } else {
                            dead.push((status.id, status.detail));
                        }
                    }
                }
                Err(error) => {
                    tracing::debug!(%error, ?protocol, "не удалось получить состояния туннелей")
                }
            }
        }
        // Не обнуляем backoff на первом же `up` после restart: процесс мог
        // подняться и снова упасть через секунду. Только туннель, переживший
        // окно отложенной повторной попытки, считается стабильным.
        let now = tokio::time::Instant::now();
        {
            let mut health = self.health.lock().await;
            for id in alive {
                if let Some(recovery) = health.tunnel_recoveries.get_mut(&id) {
                    recovery.failed_probes = 0;
                }
                let stable = health
                    .tunnel_recoveries
                    .get(&id)
                    .and_then(|recovery| recovery.next_attempt)
                    .is_none_or(|at| now >= at);
                if stable {
                    health.tunnel_recoveries.remove(&id);
                }
            }
        }
        let mut changed = Vec::new();
        for (id, detail) in dead {
            if !candidates.iter().any(|(candidate, _)| candidate == &id) {
                continue;
            }
            let confirmed = {
                let mut health = self.health.lock().await;
                let recovery = health.tunnel_recoveries.entry(id.clone()).or_default();
                recovery.failed_probes = recovery.failed_probes.saturating_add(1);
                if recovery.failed_probes < 2 {
                    tracing::warn!(id = %id, ?detail, "туннель не прошёл health-пробу; подтверждение на следующем проходе");
                    false
                } else {
                    recovery.failed_probes = 0;
                    true
                }
            };
            if !confirmed {
                continue;
            }
            tracing::warn!(id = %id, ?detail, "потеря туннеля подтверждена двумя пробами: подготовка восстановления");
            let reason = detail
                .map(|detail| format!("{detail}; подготовка восстановления"))
                .unwrap_or_else(|| {
                    "VPN-туннель не работает; подготовка восстановления".to_string()
                });
            let mut runtime = self.runtime.lock().await;
            if let Some(entry) = runtime.get_mut(&id) {
                if !entry.health_degraded
                    && matches!(entry.state, BottleState::Up | BottleState::Degraded { .. })
                {
                    entry.state = BottleState::Degraded { reason };
                    entry.health_degraded = true;
                    changed.push(runtime_snapshot(&id, entry));
                }
            }
        }
        for state in changed {
            self.emit_runtime(state);
        }
        self.restore_after_recovery().await;
    }

    /// Смерть агента: только env-бутылки недоступного appliance получают
    /// локальную метку `Degraded` (T11). Например, ожидание ответа NGate не
    /// должно останавливать уже работающие Main-бутылки. Слушатели и задачи
    /// демона не трогаем — после восстановления они заменяются пере-подъёмом.
    async fn degrade_env_bottles(&self, appliances: ApplianceHealth) {
        const REASON: &str =
            "агент аплаенса не отвечает (WSL не работает?); авто-восстановление продолжается";
        let changed: Vec<RuntimeState> = {
            let mut runtime = self.runtime.lock().await;
            let registry = self.registry.read().expect("реестр профилей");
            let mut changed = Vec::new();
            for (id, entry) in runtime.iter_mut() {
                if entry.health_degraded
                    || !matches!(entry.state, BottleState::Up | BottleState::Degraded { .. })
                {
                    continue;
                }
                let is_ngate = registry.get(id).is_some_and(|full| {
                    matches!(
                        full.profile.vpn,
                        VpnConfig::Env {
                            protocol: TunnelProtocol::Ngate,
                            ..
                        }
                    )
                });
                let target_alive = if is_ngate {
                    appliances.ngate
                } else {
                    appliances.main
                };
                if target_alive != Some(false) {
                    continue;
                }
                entry.state = BottleState::Degraded {
                    reason: REASON.to_string(),
                };
                entry.health_degraded = true;
                changed.push(runtime_snapshot(id, entry));
                tracing::warn!(id = %id, "бутылка деградирована: агент аплаенса недоступен");
            }
            changed
        };
        for state in changed {
            self.emit_runtime(state);
        }
    }

    /// Восстановление env-бутылок после возвращения агента либо завершения
    /// туннеля. Сначала состояние сверяется с аплаенсом: живой туннель
    /// принимается без stop → start, с сохранением слушателей, relay-задач
    /// и instance-поколения. Полный перезапуск нужен только для `down` либо
    /// отсутствующего id. OTP-бутылки после настоящей потери туннеля
    /// автоматически не поднимаются: новый процесс VPN мог бы запросить
    /// второй фактор.
    async fn restore_after_recovery(&self) {
        let candidates: Vec<(String, TunnelProtocol)> = {
            let runtime = self.runtime.lock().await;
            let health = self.health.lock().await;
            let registry = self.registry.read().expect("реестр профилей");
            let now = tokio::time::Instant::now();
            runtime
                .iter()
                .filter(|(_, entry)| {
                    entry.health_degraded
                        && matches!(entry.state, BottleState::Up | BottleState::Degraded { .. })
                })
                .filter(|(id, _)| {
                    health
                        .tunnel_recoveries
                        .get(*id)
                        .and_then(|recovery| recovery.next_attempt)
                        .is_none_or(|at| now >= at)
                })
                .map(|(id, _)| {
                    let protocol = registry.get(id).map_or(TunnelProtocol::WireGuard, |full| {
                        match full.profile.vpn {
                            VpnConfig::Env { protocol, .. } => protocol,
                            VpnConfig::Host { .. } => TunnelProtocol::WireGuard,
                        }
                    });
                    (id.clone(), protocol)
                })
                .collect()
        };
        let main_needed = candidates
            .iter()
            .any(|(_, protocol)| *protocol != TunnelProtocol::Ngate);
        let ngate_needed = candidates
            .iter()
            .any(|(_, protocol)| *protocol == TunnelProtocol::Ngate);
        let mut main_states: Option<HashMap<String, String>> = None;
        let mut ngate_states: Option<HashMap<String, String>> = None;
        for (needed, protocol) in [
            (main_needed, TunnelProtocol::WireGuard),
            (ngate_needed, TunnelProtocol::Ngate),
        ] {
            if !needed {
                continue;
            }
            match self.connect.tunnel_states_for(protocol).await {
                Ok(states) => {
                    let states = states
                        .into_iter()
                        .map(|status| (status.id, status.state))
                        .collect();
                    if protocol == TunnelProtocol::Ngate {
                        ngate_states = Some(states);
                    } else {
                        main_states = Some(states);
                    }
                }
                Err(error) => {
                    tracing::warn!(%error, ?protocol, "не удалось сверить состояния туннелей: перезапуск отложен до следующей health-пробы");
                }
            }
        }

        for (id, protocol) in candidates {
            let states = if protocol == TunnelProtocol::Ngate {
                &ngate_states
            } else {
                &main_states
            };
            let Some(states) = states else {
                tracing::info!(id = %id, ?protocol, "восстановление отложено: фактическое состояние туннеля неизвестно");
                continue;
            };
            if states.get(&id).is_some_and(|state| state.as_str() == "up") {
                // Между Status и этим локом пользователь мог остановить
                // бутылку. Воскрешаем только запись, всё ещё ожидающую
                // health-восстановления; чужой stop/restart не перезаписываем.
                let adopted = {
                    let mut runtime = self.runtime.lock().await;
                    let mut health = self.health.lock().await;
                    let mut changed = None;
                    if let Some(entry) = runtime.get_mut(&id) {
                        if entry.health_degraded
                            && matches!(entry.state, BottleState::Up | BottleState::Degraded { .. })
                        {
                            entry.state = BottleState::Up;
                            entry.health_degraded = false;
                            health.tunnel_recoveries.remove(&id);
                            changed = Some(runtime_snapshot(&id, entry));
                        }
                    }
                    changed
                };
                if let Some(state) = adopted {
                    tracing::info!(id = %id, ?protocol, "аплаенс подтвердил живой туннель: состояние синхронизировано без перезапуска");
                    self.emit_runtime(state);
                }
                continue;
            }

            let manual_reason = {
                let registry = self.registry.read().expect("реестр профилей");
                registry.get(&id).and_then(|full| match full.profile.vpn {
                    VpnConfig::Env { otp: true, .. } => Some(
                        "VPN-подключение прервано. Для повторного запуска нужен одноразовый код: нажмите «Старт» вручную"
                            .to_string(),
                    ),
                    _ => None,
                })
            };
            // Окно восстановления: пользовательский stop между нашим
            // stop и start — команда «не поднимай обратно» (рулинг
            // M3-бэклога): no-op stop смотрит в restoring и ставит
            // user_abort.
            self.health.lock().await.restoring.insert(id.clone());
            match self.stop(&id).await {
                Ok(CliReply::Stopped { .. }) => {
                    if self.health.lock().await.user_abort.remove(&id) {
                        tracing::info!(id = %id, "восстановление отменено пользователем");
                        self.health.lock().await.restoring.remove(&id);
                        continue;
                    }
                    let delay = {
                        let mut health = self.health.lock().await;
                        let recovery = health.tunnel_recoveries.entry(id.clone()).or_default();
                        let delay = self.resilience.tunnel_backoff(recovery.attempts);
                        recovery.attempts = recovery.attempts.saturating_add(1);
                        recovery.next_attempt = Some(tokio::time::Instant::now() + delay);
                        delay
                    };
                    tracing::info!(id = %id, ?delay, "задержка перед следующим автоматическим восстановлением назначена");
                    if let Some(reason) = manual_reason {
                        tracing::info!(id = %id, "автовосстановление с OTP пропущено: нужен ручной запуск");
                        self.fail_recovery(&id, reason).await;
                    } else if let Err(error) = self.start_inner(&id).await {
                        tracing::warn!(id = %id, %error, "восстановление бутылки не удалось");
                        self.fail_recovery(&id, error.to_string()).await;
                    }
                }
                _ => tracing::info!(id = %id, "восстановление пропущено: бутылка уже остановлена"),
            }
            self.health.lock().await.restoring.remove(&id);
        }
    }

    /// Оставляет неудачно восстановленную бутылку видимой в статусе.
    async fn fail_recovery(&self, id: &str, reason: String) {
        self.runtime.lock().await.insert(
            id.to_string(),
            Runtime {
                state: BottleState::Failed {
                    reason: reason.clone(),
                },
                generation: 0,
                health_degraded: false,
                listeners: None,
                tasks: JoinSet::new(),
            },
        );
        self.emit_status(id).await;
        let mut ctx = serde_json::Map::new();
        ctx.insert("id".to_string(), id.to_string().into());
        ctx.insert("reason".to_string(), reason.into());
        self.emit_event("bottle.failed", ctx);
    }

    /// Разбирает накопленные смерти relay-задач env-бутылок: живая
    /// (`up`/`degraded`) бутылка получает `Degraded{причина}` — не
    /// `failed`: туннель и остальные релеи живут (T11, п.3).
    async fn collect_relay_deaths(&self) {
        let deaths: Vec<RelayDeath> = {
            let mut rx = self.relay_rx.lock().await;
            let mut drained = Vec::new();
            while let Ok(death) = rx.try_recv() {
                drained.push(death);
            }
            drained
        };
        for death in deaths {
            let changed = {
                let mut runtime = self.runtime.lock().await;
                match runtime.get_mut(&death.id) {
                    Some(entry)
                        if matches!(
                            entry.state,
                            BottleState::Up | BottleState::Degraded { .. }
                        ) =>
                    {
                        entry.state = BottleState::Degraded {
                            reason: death.reason.clone(),
                        };
                        tracing::warn!(id = %death.id, reason = %death.reason, "relay-задача погибла: бутылка деградирована");
                        Some(runtime_snapshot(&death.id, entry))
                    }
                    // Остановленную/упавшую бутылку смерть её задачи не
                    // оживляет и не перезаписывает её состояние.
                    _ => None,
                }
            };
            if let Some(state) = changed {
                self.emit_runtime(state);
            }
        }
    }

    /// Поднимает бутылку: env — по спеке §7.1, host — делегируется
    /// [`HostManager`] (спека §7.2).
    ///
    /// Три фазы: (1) короткий лок — пометка `starting` со свежим номером
    /// поколения (активная бутылка — no-op по §5.2); (2) без лока — резерв
    /// портов, соединение с агентом, `Up` с текстом конфига → `Ready` и
    /// задачи проброса; (3) короткий лок — запись результата (`up`/`failed`),
    /// если поколение записи всё ещё наше; иначе (выиграл `stop` или
    /// перезапуск) — полный teardown СВОИХ ресурсов, вплоть до `Down`
    /// агенту за уже отправленный `Up`.
    ///
    /// `Err` возможен только при чтении профиля из реестра; остальные
    /// неудачи — `Ok(CliReply::Error)` с бутылкой в состоянии `failed`.
    ///
    /// Конфиг и креды (OpenVPN `auth-user-pass`) берутся из записи
    /// реестра: GUI хранит их в зашифрованной БД и присылает в
    /// SyncProfiles/UpsertProfile. Если конфиг требует авторизацию, а
    /// сохранённых кредов нет — `Ok(CliReply::Error)` ДО маркера
    /// `starting` с подсказкой обновить их через «Логин и пароль»
    /// (0.3: интерактивного запроса кредов у демона больше нет).
    pub async fn start(&self, id: &str) -> Result<CliReply, DaemonError> {
        let _lifecycle_guard = self.lifecycle.read().await;
        self.start_inner(id).await
    }

    /// Запуск при уже удерживаемом read-guard жизненного цикла.
    /// Health вызывает этот метод напрямую: повторный read-lock во время
    /// ожидающего shutdown/write-lock привёл бы к взаимной блокировке.
    async fn start_inner(&self, id: &str) -> Result<CliReply, DaemonError> {
        if self.shutting_down.load(Ordering::SeqCst) {
            return Ok(CliReply::Error {
                message: "демон останавливается — запуск новых бутылок запрещён".to_string(),
            });
        }
        let full = {
            let registry = self.registry.read().expect("реестр профилей");
            if registry.is_empty() {
                return Err(DaemonError::NotInRegistryEmpty { id: id.to_string() });
            }
            registry
                .get(id)
                .ok_or_else(|| DaemonError::NotFound { id: id.to_string() })?
        };
        let profile = full.profile.clone();
        if profile.kind == BottleKind::Host {
            // Спека §7.2 (host-бутылки) — жизненный цикл в host-менеджере.
            return self.host.start(&profile).await;
        }

        // Предпроверка кредов до маркера starting и до обращения к
        // аплаенсу: голый auth-user-pass без кредов оборачивался
        // мгновенным exit openvpn («could not read Auth username from
        // stdin») и невнятным TUNNEL_FAILED. Битый/отсутствующий конфиг
        // здесь не разбираем — его диагностирует фаза 2, как раньше.
        if full.credentials.is_none()
            && matches!(
                &profile.vpn,
                VpnConfig::Env {
                    protocol: TunnelProtocol::OpenVpn,
                    ..
                }
            )
        {
            if let Some(text) = &full.config_text {
                if bottle_core::profile::openvpn_config_needs_auth(text) {
                    tracing::info!(
                        id,
                        "конфиг требует auth-user-pass, а сохранённых кредов нет"
                    );
                    return Ok(CliReply::Error {
                        message: format!(
                            "бутылка «{id}»: нет сохранённого логина/пароля — \
                             обновите их кнопкой «Логин и пароль»"
                        ),
                    });
                }
            }
        }

        // Фаза 1: пометка starting; активная бутылка — no-op (RF#3).
        // Поколение = персистентный seed запуска (старшие биты) + счётчик
        // стартов (младшие): у любых двух запусков демона множества
        // поколений не пересекаются (T11).
        let counter = self.generations.fetch_add(1, Ordering::Relaxed);
        debug_assert!(
            counter < (1 << INSTANCE_COUNTER_BITS),
            "счётчик поколений вышел за младшие {INSTANCE_COUNTER_BITS} бит"
        );
        let generation = (self.boot_seed << INSTANCE_COUNTER_BITS) | counter;
        {
            let mut runtime = self.runtime.lock().await;
            if let Some(existing) = runtime.get(id) {
                if is_active(&existing.state) {
                    tracing::warn!(
                        id,
                        state = existing.state.as_str(),
                        "бутылка уже активна: повторный start без действия"
                    );
                    return Ok(CliReply::Started { id: id.to_string() });
                }
            }
            runtime.insert(
                id.to_string(),
                Runtime {
                    state: BottleState::Starting,
                    generation,
                    health_degraded: false,
                    listeners: None,
                    tasks: JoinSet::new(),
                },
            );
        }
        self.emit_runtime(RuntimeState {
            id: id.to_string(),
            state: BottleState::Starting,
            socks5: None,
            forwards: Vec::new(),
        });

        // Фаза 2: длинные операции без лока; instance-поколение этого
        // старта сопровождает Up (агент сохранит его с бутылкой).
        let outcome = self
            .provision(&profile, full.config_text, full.credentials, generation)
            .await;

        // Фаза 3: короткий лок. Маркер жив, только если в карте лежит
        // запись нашего поколения: stop вынимает запись, перезапуск
        // кладёт новую с другим номером; чужую запись не трогаем.
        let mut runtime = self.runtime.lock().await;
        let marker_alive = runtime.get(id).is_some_and(|r| r.generation == generation);
        match outcome {
            Ok(made) if marker_alive => {
                let socks5_port = made
                    .listeners
                    .socks5
                    .local_addr()
                    .ok()
                    .map(|addr| addr.port());
                let launch_forwards = made.listeners.forward_specs();
                runtime.insert(
                    id.to_string(),
                    Runtime {
                        state: BottleState::Up,
                        generation,
                        health_degraded: false,
                        listeners: Some(made.listeners),
                        tasks: made.tasks,
                    },
                );
                drop(runtime);
                self.emit_status(id).await;
                tracing::info!(id, "бутылка поднята");
                let mut ctx = serde_json::Map::new();
                ctx.insert("id".to_string(), id.into());
                ctx.insert("port".to_string(), socks5_port.unwrap_or_default().into());
                self.emit_event("bottle.up", ctx);
                if let Some(command) = &profile.expose.launch {
                    crate::launch::spawn_launch(command, socks5_port, &launch_forwards);
                }
                Ok(CliReply::Started { id: id.to_string() })
            }
            Ok(mut made) => {
                // Гонку выиграл stop (записи нет) или перезапуск (в карте
                // запись чужого, более нового поколения): разобрать всё
                // сделанное ЭТИМ запуском — задачи, слушатели — и дождаться
                // освобождения портов. `Down` отправляем ВСЕГДА с
                // поколением этого старта: агент опускает только совпавшее
                // поколение, чужое отвергается STALE_INSTANCE (трактуется
                // как успех) — бутылке победителя он не вредит. Пропуск
                // Down после перезапуска оставлял бы в аплаенсе
                // бутылку-призрак проигравшего старта, навсегда
                // блокирующую id (`ALREADY_UP`) — Finding 2 ревью.
                drop(runtime);
                made.tasks.abort_all();
                while made.tasks.join_next().await.is_some() {
                    // Результат (в т.ч. cancellation) не важен — ждём
                    // завершения, чтобы порты освободились до ответа.
                }
                drop(made.listeners);
                if let Err(error) = self.send_down(id, generation).await {
                    tracing::warn!(
                        id,
                        %error,
                        "не удалось опустить бутылку в аплаенсе после гонки stop/start"
                    );
                }
                Ok(CliReply::Error {
                    message: "бутылка остановлена во время запуска".to_string(),
                })
            }
            Err(reason) => {
                if marker_alive {
                    runtime.insert(
                        id.to_string(),
                        Runtime {
                            state: BottleState::Failed {
                                reason: reason.clone(),
                            },
                            generation,
                            health_degraded: false,
                            listeners: None,
                            tasks: JoinSet::new(),
                        },
                    );
                }
                drop(runtime);
                self.emit_status(id).await;
                tracing::warn!(id, %reason, "поднятие бутылки не удалось");
                let mut ctx = serde_json::Map::new();
                ctx.insert("id".to_string(), id.into());
                ctx.insert("reason".to_string(), reason.clone().into());
                self.emit_event("bottle.failed", ctx);
                Ok(CliReply::Error { message: reason })
            }
        }
    }

    /// Финальный shutdown: запрещает новые старты, ждёт уже идущие и только
    /// затем останавливает весь runtime. Health-восстановление по тому же
    /// флагу прекращается ДО teardown, а не после отмены pipe-сервера.
    /// Если `Down` не подтверждён, соответствующая dedicated WSL VM
    /// завершается принудительно — VPN не должен пережить остановку демона.
    pub async fn shutdown(&self) -> Vec<String> {
        self.shutting_down.store(true, Ordering::SeqCst);
        let _lifecycle_guard = self.lifecycle.write().await;
        let failed = self.stop_all().await;
        if failed.is_empty() {
            return failed;
        }

        let failed_with_protocols: Vec<(String, Option<TunnelProtocol>)> = {
            let registry = self.registry.read().expect("реестр профилей");
            failed
                .into_iter()
                .map(|id| {
                    let protocol = match registry.get(&id) {
                        Some(full) => match full.profile.vpn {
                            VpnConfig::Env { protocol, .. } => protocol,
                            // Host VPN не живёт в WSL: завершать appliance из-за
                            // ошибки остановки Windows-клиента нельзя.
                            VpnConfig::Host { .. } => return (id, None),
                        },
                        // Runtime без профиля historically относится к Main.
                        None => TunnelProtocol::WireGuard,
                    };
                    (id, Some(protocol))
                })
                .collect()
        };
        let mut unresolved: Vec<(String, Option<TunnelProtocol>)> = failed_with_protocols;
        for protocol in [TunnelProtocol::WireGuard, TunnelProtocol::Ngate] {
            if !unresolved
                .iter()
                .any(|(_, current)| *current == Some(protocol))
            {
                continue;
            }
            match self.connect.terminate_for(protocol).await {
                Ok(()) => {
                    tracing::warn!(
                        ?protocol,
                        "Down не подтверждён: appliance завершён принудительно"
                    );
                    unresolved.retain(|(_, current)| *current != Some(protocol));
                }
                Err(error) => {
                    tracing::error!(?protocol, %error, "аварийное завершение appliance не удалось");
                }
            }
        }
        unresolved.into_iter().map(|(id, _)| id).collect()
    }

    /// Останавливает все активные бутылки по одной (best effort) — перед
    /// полным сбросом аплаенса (`upgrade --force`). Для завершения демона
    /// используется [`BottleManager::shutdown`], блокирующий новые старты.
    /// Возвращает id бутылок, которые остановить не удалось.
    pub async fn stop_all(&self) -> Vec<String> {
        let ids: Vec<String> = self
            .status()
            .await
            .into_iter()
            .filter(|state| {
                matches!(
                    state.state,
                    BottleState::Starting
                        | BottleState::Up
                        | BottleState::Degraded { .. }
                        | BottleState::Stopping
                )
            })
            .map(|state| state.id)
            .collect();
        let mut failed = Vec::new();
        for id in ids {
            match self.stop(&id).await {
                Ok(CliReply::Error { .. }) | Err(_) => failed.push(id),
                Ok(_) => {}
            }
        }
        failed
    }

    /// Опускает бутылку: env — `Down` агенту, задачи и слушатели — вниз;
    /// host — делегируется [`HostManager`] (спека §7.2, шаг 6).
    ///
    /// Ошибки агента не мешают локальному teardown (агент мог упасть);
    /// не запущенная бутылка — понятная ошибка, не сбой.
    pub async fn stop(&self, id: &str) -> Result<CliReply, DaemonError> {
        // Отменяем окна этой бутылки: их продолжения не должны отправить
        // запоздалый код уже после Down.
        let cancelled: Vec<_> = {
            let mut pending = self.pending_otp.lock().await;
            pending
                .iter_mut()
                .filter(|((bottle_id, _), _)| bottle_id == id)
                .filter_map(|(_, challenge)| challenge.response.take())
                .collect()
        };
        drop(cancelled);
        // Маршрутизация. Сначала runtime-состояние: host-сессия могла
        // остаться при удалённом/битом профиле, и её нужно разобрать
        // (T11 carried minor из T9/T10 — не отвечать «не запущена» на
        // живую сессию); затем kind профиля.
        if self.host.has_active_session(id).await {
            return self.host.stop(id).await;
        }
        let kind = self
            .registry
            .read()
            .expect("реестр профилей")
            .get(id)
            .map(|full| full.profile.kind);
        if kind == Some(BottleKind::Host) {
            return self.host.stop(id).await;
        }
        // Короткий лок: активную бутылку вынуть из карты целиком.
        let runtime = {
            let mut runtime = self.runtime.lock().await;
            if runtime.get(id).is_some_and(|r| is_active(&r.state)) {
                runtime.remove(id)
            } else {
                None
            }
        };
        let Some(mut runtime) = runtime else {
            // Повторный stop уже остановленной — no-op с
            // предупреждением, не ошибка (спека §5.2). Исключение —
            // окно восстановления: health уже снял бутылку своим
            // stop, start ещё не начался; пользовательский stop здесь
            // означает «не поднимай обратно» (рулинг M3-бэклога).
            {
                let mut health = self.health.lock().await;
                if health.restoring.contains(id) {
                    health.user_abort.insert(id.to_string());
                    tracing::info!(id, "пользовательский stop в окне восстановления");
                }
            }
            return Ok(CliReply::Stopped {
                id: id.to_string(),
                warning: Some("не была запущена".to_string()),
            });
        };
        runtime.state = BottleState::Stopping;
        self.emit_runtime(runtime_snapshot(id, &runtime));

        // Down несёт поколение вынутой записи — опускаем именно свою
        // бутылку (чужую агент отвергнет STALE_INSTANCE).
        let down_error = self.send_down(id, runtime.generation).await.err();
        if let Some(error) = &down_error {
            tracing::warn!(id, %error, "агенту не удалось отправить Down; продолжаю локальную остановку");
        }

        // Погасить задачи (join — чтобы порты гарантированно освободились
        // до ответа) и закрыть слушатели.
        runtime.tasks.abort_all();
        while runtime.tasks.join_next().await.is_some() {
            // Результат (в т.ч. cancellation) не важен — ждём завершения.
        }
        runtime.listeners = None;
        self.emit_runtime(RuntimeState {
            id: id.to_string(),
            state: BottleState::Stopped,
            socks5: None,
            forwards: Vec::new(),
        });
        if let Some(error) = down_error {
            tracing::warn!(id, "локальная остановка завершена без подтверждения агента");
            return Ok(CliReply::Error {
                message: format!(
                    "Локальные пробросы остановлены, но VPN в appliance не подтвердил остановку: {error}"
                ),
            });
        }
        tracing::info!(id, "бутылка остановлена");
        Ok(CliReply::Stopped {
            id: id.to_string(),
            warning: None,
        })
    }

    /// Рантайм-состояние всех бутылок (включая `failed` и host-сессии),
    /// по id.
    pub async fn status(&self) -> Vec<RuntimeState> {
        let runtime = self.runtime.lock().await;
        let mut bottles: Vec<RuntimeState> = runtime
            .iter()
            .map(|(id, entry)| runtime_snapshot(id, entry))
            .collect();
        drop(runtime);
        bottles.extend(self.host.status().await);
        bottles.sort_by(|a, b| a.id.cmp(&b.id));
        bottles
    }

    /// Версия основного апплайенса из последнего успешного handshake.
    pub async fn appliance_version(&self) -> Option<String> {
        self.appliance_version_for(bottle_core::ipc::ApplianceTarget::Main)
            .await
    }

    /// Версия конкретного appliance, не смешанная с версией другой VM.
    pub async fn appliance_version_for(
        &self,
        target: bottle_core::ipc::ApplianceTarget,
    ) -> Option<String> {
        self.appliance_versions.lock().await.get(&target).cloned()
    }

    /// Запоминает версию основного appliance из свежего handshake.
    pub async fn remember_appliance_version(&self, version: &str) {
        self.remember_appliance_version_for(bottle_core::ipc::ApplianceTarget::Main, version)
            .await;
    }

    /// Запоминает версию конкретного appliance.
    pub async fn remember_appliance_version_for(
        &self,
        target: bottle_core::ipc::ApplianceTarget,
        version: &str,
    ) {
        self.appliance_versions
            .lock()
            .await
            .insert(target, version.to_string());
    }

    /// Активная проверка основного appliance без Up и переимпорта.
    pub async fn probe_appliance(&self) -> Result<String, DaemonError> {
        self.probe_appliance_for(bottle_core::ipc::ApplianceTarget::Main)
            .await
    }

    /// Wake + Hello нужной VM. Вызывать только для уже установленной
    /// дистрибуции: чистая машина сохраняет отложенный первый импорт.
    pub async fn probe_appliance_for(
        &self,
        target: bottle_core::ipc::ApplianceTarget,
    ) -> Result<String, DaemonError> {
        let protocol = match target {
            bottle_core::ipc::ApplianceTarget::Main => TunnelProtocol::WireGuard,
            bottle_core::ipc::ApplianceTarget::Ngate => TunnelProtocol::Ngate,
        };
        let handle = self.connect.connect_for(protocol).await?;
        let version = handle.appliance_version.clone();
        self.remember_appliance_version_for(target, &version).await;
        Ok(version)
    }

    /// Проверка `Status` именно той VM, которая обслуживает цель.
    pub async fn appliance_alive_for(&self, target: bottle_core::ipc::ApplianceTarget) -> bool {
        match target {
            bottle_core::ipc::ApplianceTarget::Main => self.connect.alive().await,
            bottle_core::ipc::ApplianceTarget::Ngate => {
                self.connect.alive_for(TunnelProtocol::Ngate).await
            }
        }
    }

    /// Выполняет Up как конечный автомат: между запросом Up и Ready может
    /// быть любое число фактических challenge, каждый с новым request_id.
    async fn send_up(
        &self,
        handle: &mut ApplianceHandle,
        request: AgentRequest,
    ) -> Result<AgentReply, String> {
        let mut reply = handle
            .send(request)
            .await
            .map_err(|error| error.to_string())?;
        loop {
            let AgentReply::OtpRequested {
                id,
                request_id,
                prompt,
            } = reply
            else {
                return Ok(reply);
            };
            match self.await_otp(&id, request_id, prompt).await {
                Ok(code) => {
                    let sent = handle
                        .send(AgentRequest::SubmitOtp {
                            id: id.clone(),
                            request_id,
                            code,
                        })
                        .await;
                    self.finish_otp(&id, request_id).await;
                    reply = sent.map_err(|error| error.to_string())?;
                }
                Err(reason) => {
                    let _ = handle
                        .send(AgentRequest::CancelOtp {
                            id: id.clone(),
                            request_id,
                        })
                        .await;
                    self.finish_otp(&id, request_id).await;
                    return Err(reason);
                }
            }
        }
    }

    /// Фаза 2 `start`: резерв портов, `Up` с текстом конфига → `Ready`,
    /// задачи проброса. При ошибке всё сделанное освобождается
    /// (резерв-слушатели дропаются — порты свободны). `instance` —
    /// поколение этого старта, оно сопровождает `Up` и компенсирующий
    /// `Down` (агент хранит его с бутылкой). `config` — текст конфига
    /// туннеля из реестра (`None` — конфиг не задан: ошибка старта).
    async fn provision(
        &self,
        profile: &BottleProfile,
        config: Option<String>,
        credentials: Option<VpnCredentials>,
        instance: u64,
    ) -> Result<Provisioned, String> {
        let VpnConfig::Env { protocol, .. } = &profile.vpn else {
            return Err("конфиг есть только у env-бутылок".to_string()); // start() уже отфильтровал
        };
        let protocol = *protocol;

        let selection = reserve_ports(profile)?;
        let config = config.ok_or_else(|| {
            format!(
                "бутылка «{}»: конфиг не задан — откройте бутылку на редактирование \
                 и вставьте конфигурацию туннеля",
                profile.id
            )
        })?;

        let mut handle = self
            .connect
            .connect_for(protocol)
            .await
            .map_err(|error| format!("аплаенс недоступен: {error}"))?;
        let vm_ip = handle.vm_ip;
        self.remember_appliance_version_for(
            if protocol == TunnelProtocol::Ngate {
                bottle_core::ipc::ApplianceTarget::Ngate
            } else {
                bottle_core::ipc::ApplianceTarget::Main
            },
            &handle.appliance_version,
        )
        .await;

        // Up; PORT_BUSY → перевыбор динамических портов (фиксированные
        // бинды сохраняются — их порт изменить нельзя) и повтор ровно
        // один раз (RF#5). Повтор — то же поколение: instance у обеих
        // попыток одинаков. Креды уходят в оба Up.
        let selection = match self
            .send_up(
                &mut handle,
                up_args(
                    profile,
                    protocol,
                    config.clone(),
                    &selection,
                    credentials.clone(),
                    instance,
                )?,
            )
            .await
        {
            Ok(AgentReply::Ready { .. }) => selection,
            Ok(AgentReply::Error { code, .. }) if code == err::PORT_BUSY => {
                tracing::warn!(id = %profile.id, "агент сообщил PORT_BUSY: перевыбор портов");
                let retry = retry_ports(profile, selection)?;
                match self
                    .send_up(
                        &mut handle,
                        up_args(profile, protocol, config, &retry, credentials, instance)?,
                    )
                    .await
                {
                    Ok(AgentReply::Ready { .. }) => retry,
                    Ok(AgentReply::Error { code, message }) if code == err::PORT_BUSY => {
                        return Err(port_busy_after_retry(profile, &message))
                    }
                    Ok(AgentReply::Error { code, message }) => {
                        return Err(agent_error(code, message))
                    }
                    Ok(other) => return Err(unexpected_reply(&other)),
                    Err(error) => return Err(error.to_string()),
                }
            }
            Ok(AgentReply::Error { code, message }) => return Err(agent_error(code, message)),
            Ok(other) => return Err(unexpected_reply(&other)),
            Err(error) => return Err(error.to_string()),
        };

        // Ready: relay агента уже слушает vm_ip:port — перестроить резерв
        // на serve_forward(127.0.0.1:port → vm_ip:port). Задачи получают
        // исходные слушатели; их дубликаты остаются в рантайме бутылки.
        // Если задачи не поднялись, бутылка уже создана в аплаенсе —
        // опустить её (`Down` за наш `Up`) и вернуть ошибку.
        let mut tasks = JoinSet::new();
        let listeners = match spawn_forwards(
            &mut tasks,
            selection,
            vm_ip,
            &profile.id,
            Arc::clone(&self.relay_serve),
            self.relay_tx.clone(),
        ) {
            Ok(listeners) => listeners,
            Err(reason) => {
                tasks.abort_all();
                while tasks.join_next().await.is_some() {}
                if let Err(error) = handle
                    .send(AgentRequest::Down {
                        id: profile.id.clone(),
                        instance,
                    })
                    .await
                {
                    tracing::warn!(id = %profile.id, %error, "Down после неудачного старта не дошёл");
                }
                return Err(reason);
            }
        };
        Ok(Provisioned { listeners, tasks })
    }

    /// Отправляет агенту `Down` с instance-поколением бутылки.
    ///
    /// `NOT_FOUND` (бутылки в аплаенсе уже нет) и `STALE_INSTANCE`
    /// (под этим id живёт бутылка чужого, более нового поколения —
    /// выиграл рестарт; своя уже заменена) считаются успехом: в обоих
    /// случаях опускать нечего, защита живой бутылки сработала.
    async fn send_down(&self, id: &str, instance: u64) -> Result<(), DaemonError> {
        let protocol = self
            .registry
            .read()
            .expect("реестр профилей")
            .get(id)
            .and_then(|full| match full.profile.vpn {
                VpnConfig::Env { protocol, .. } => Some(protocol),
                VpnConfig::Host { .. } => None,
            })
            .unwrap_or(TunnelProtocol::WireGuard);
        let mut handle = self.connect.connect_for(protocol).await?;
        self.remember_appliance_version_for(
            if protocol == TunnelProtocol::Ngate {
                bottle_core::ipc::ApplianceTarget::Ngate
            } else {
                bottle_core::ipc::ApplianceTarget::Main
            },
            &handle.appliance_version,
        )
        .await;
        let request = AgentRequest::Down {
            id: id.to_string(),
            instance,
        };
        match handle.send(request).await {
            Ok(AgentReply::Ok) => Ok(()),
            Ok(AgentReply::Error { code, .. }) if code == err::NOT_FOUND => Ok(()),
            Ok(AgentReply::Error { code, .. }) if code == err::STALE_INSTANCE => {
                tracing::info!(
                    id,
                    instance,
                    "агент сохранил бутылку чужого поколения (STALE_INSTANCE)"
                );
                Ok(())
            }
            Ok(AgentReply::Error { code, message }) => Err(DaemonError::Appliance(format!(
                "агент отверг Down ({code}): {message}"
            ))),
            Ok(other) => Err(DaemonError::Appliance(format!(
                "неожиданный ответ агента на Down: {other:?}"
            ))),
            Err(error) => Err(error),
        }
    }
}

fn validate_otp(code: &str) -> Result<(), String> {
    if code.trim().is_empty() {
        return Err("введите одноразовый код".to_string());
    }
    if code.len() > 256 || code.chars().count() > 256 {
        return Err("одноразовый код слишком длинный (максимум 256 символов)".to_string());
    }
    if code.contains(['\0', '\r', '\n']) {
        return Err(
            "одноразовый код должен быть одной строкой без управляющих символов".to_string(),
        );
    }
    Ok(())
}

/// Снимок одной env-бутылки со всеми живыми портами.
fn runtime_snapshot(id: &str, runtime: &Runtime) -> RuntimeState {
    let (socks5, forwards) = match &runtime.listeners {
        Some(listeners) => (
            listeners.socks5.local_addr().ok().map(|addr| addr.port()),
            listeners.forward_specs(),
        ),
        None => (None, Vec::new()),
    };
    RuntimeState {
        id: id.to_string(),
        state: runtime.state.clone(),
        socks5,
        forwards,
    }
}

/// Активные состояния: повторный start — no-op, stop — вынимает запись.
fn is_active(state: &BottleState) -> bool {
    matches!(
        state,
        BottleState::Starting
            | BottleState::Up
            | BottleState::Degraded { .. }
            | BottleState::Stopping
    )
}

/// Резервирует слушатели портов: автоподбор из 49152–65535 для нулевых
/// портов, точный bind для фиксированных (занятый порт — понятная ошибка).
/// Резерв — сам слушатель: порт занят, пока слушатель жив.
/// Переиспользуется host-менеджером (релеи host-бутылок на 127.0.0.1).
pub(crate) fn reserve_ports(profile: &BottleProfile) -> Result<HostListeners, String> {
    let socks5 = match profile.expose.socks5 {
        0 => reserve_dynamic_port()?,
        port => bind_reserved(port, "SOCKS5")?,
    };
    let mut forwards = Vec::with_capacity(profile.expose.forwards.len());
    for spec in &profile.expose.forwards {
        let listener = match spec.listen {
            0 => reserve_dynamic_port()?,
            port => bind_reserved(port, &format!("проброс на {}", spec.target))?,
        };
        let port = listener.local_addr().map_err(|e| e.to_string())?.port();
        forwards.push((
            ForwardPort {
                port,
                target: spec.target.clone(),
            },
            listener,
        ));
    }
    Ok(HostListeners { socks5, forwards })
}

/// Пересобирает резерв портов для повтора `Up` после PORT_BUSY:
/// фиксированные бинды переходят как есть (порт профиля изменить
/// нельзя — и повторный bind того же порта не нужен), перевыбираются
/// только динамические порты (новый занимается ДО освобождения
/// старого, поэтому гарантированно отличается от него).
fn retry_ports(profile: &BottleProfile, previous: HostListeners) -> Result<HostListeners, String> {
    let socks5 = if profile.expose.socks5 == 0 {
        let fresh = reserve_dynamic_port()?;
        drop(previous.socks5);
        fresh
    } else {
        previous.socks5
    };
    let mut forwards = Vec::with_capacity(profile.expose.forwards.len());
    for (spec, (_, listener)) in profile.expose.forwards.iter().zip(previous.forwards) {
        let listener = if spec.listen == 0 {
            let fresh = reserve_dynamic_port()?;
            drop(listener);
            fresh
        } else {
            listener
        };
        let port = listener.local_addr().map_err(|e| e.to_string())?.port();
        forwards.push((
            ForwardPort {
                port,
                target: spec.target.clone(),
            },
            listener,
        ));
    }
    Ok(HostListeners { socks5, forwards })
}

/// Причина неудачи, когда и повторный `Up` получил PORT_BUSY.
///
/// Если в профиле есть фиксированные порты, повтор их не меняет —
/// конфликт на стороне агента снимается только правкой профиля или
/// освобождением порта в аплаенсе; говорим об этом прямо, а не
/// маскируем кодом агента.
fn port_busy_after_retry(profile: &BottleProfile, agent_message: &str) -> String {
    let fixed: Vec<String> = [profile.expose.socks5]
        .into_iter()
        .chain(profile.expose.forwards.iter().map(|f| f.listen))
        .filter(|port| *port != 0)
        .map(|port| port.to_string())
        .collect();
    if fixed.is_empty() {
        format!("{}: {agent_message}", err::PORT_BUSY)
    } else {
        format!(
            "{}: {agent_message}; порт(ы) {} занят(ы) на стороне агента и не меняются \
             повтором — измените socks5/listen в профиле или освободите порт в аплаенсе",
            err::PORT_BUSY,
            fixed.join(", ")
        )
    }
}

/// Занимает свободный порт динамического диапазона: прямой перебор
/// 49152–65535 со случайного старта, `bind` конкретного номера.
/// Эфемерный `bind :0` не используем: на Linux-хостах его диапазон
/// (`ip_local_port_range`, обычно 32768–60999) может не пересекаться
/// с нашим окном — на CI-раннерах лотерея :0 исчерпывала все попытки.
fn reserve_dynamic_port() -> Result<StdTcpListener, String> {
    let span = u32::from(PORT_DYNAMIC_MAX - PORT_DYNAMIC_MIN) + 1;
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    let start = (nanos ^ std::process::id()) % span;
    for i in 0..PORT_DYNAMIC_ATTEMPTS {
        let port = PORT_DYNAMIC_MIN + ((start + i as u32) % span) as u16;
        match StdTcpListener::bind(("127.0.0.1", port)) {
            Ok(listener) => {
                set_nonblocking(&listener, port)?;
                return Ok(listener);
            }
            Err(_) => continue, // порт занят — следующий номер
        }
    }
    Err(format!(
        "не удалось подобрать порт в диапазоне {PORT_DYNAMIC_MIN}–{PORT_DYNAMIC_MAX}"
    ))
}

/// Биндит конкретный порт на `127.0.0.1` (занятый — понятная ошибка
/// с назначением порта) и переводит слушателя в неблокирующий режим.
fn bind_reserved(port: u16, purpose: &str) -> Result<StdTcpListener, String> {
    let listener = StdTcpListener::bind(("127.0.0.1", port))
        .map_err(|_| format!("порт 127.0.0.1:{port} занят ({purpose})"))?;
    set_nonblocking(&listener, port)?;
    Ok(listener)
}

/// Переводит зарезервированного слушателя в неблокирующий режим:
/// дубликаты наследуют режим (того же сокета/open file description),
/// а `TcpListener::from_std` требует неблокирующий сокет.
fn set_nonblocking(listener: &StdTcpListener, port: u16) -> Result<(), String> {
    listener
        .set_nonblocking(true)
        .map_err(|e| format!("порт {port}: не удалось включить неблокирующий режим: {e}"))
}

/// Собирает запрос `Up` из профиля, выбранного резерва портов и
/// instance-поколения старта (агент сохранит его с бутылкой).
fn up_args(
    profile: &BottleProfile,
    protocol: TunnelProtocol,
    config: String,
    selection: &HostListeners,
    credentials: Option<VpnCredentials>,
    instance: u64,
) -> Result<AgentRequest, String> {
    let (username, password) = credentials
        .map(|c| (Some(c.username), Some(c.password)))
        .unwrap_or((None, None));
    let otp = matches!(&profile.vpn, VpnConfig::Env { otp: true, .. });
    Ok(AgentRequest::Up(UpArgs {
        id: profile.id.clone(),
        protocol,
        config,
        dns: profile.expose.dns,
        socks5_port: selection.socks5_port()?,
        forwards: selection.forward_specs(),
        instance,
        username,
        password,
        otp,
    }))
}

/// Поднимает задачи проброса для всего резерва: SOCKS5 + пробросы,
/// каждый `127.0.0.1:port → vm_ip:port` (relay агента слушает те же
/// порты на VM). Смерть задачи (не по остановке) докладывается в
/// `reporter` — health-цикл пометит бутылку `Degraded` (T11, п.3).
fn spawn_forwards(
    tasks: &mut JoinSet<()>,
    selection: HostListeners,
    vm_ip: Ipv4Addr,
    id: &str,
    serve: RelayServe,
    reporter: mpsc::UnboundedSender<RelayDeath>,
) -> Result<HostListeners, String> {
    let socks5_port = selection.socks5_port()?;
    let HostListeners { socks5, forwards } = selection;
    let socks5 = spawn_forward(
        tasks,
        socks5,
        vm_ip,
        socks5_port,
        id,
        Arc::clone(&serve),
        reporter.clone(),
    )?;
    let mut reserved_forwards = Vec::with_capacity(forwards.len());
    for (spec, listener) in forwards {
        let port = spec.port;
        let listener = spawn_forward(
            tasks,
            listener,
            vm_ip,
            port,
            id,
            Arc::clone(&serve),
            reporter.clone(),
        )?;
        reserved_forwards.push((spec, listener));
    }
    Ok(HostListeners {
        socks5,
        forwards: reserved_forwards,
    })
}

/// Ставит слушателя на проброс `127.0.0.1:port → vm_ip:port`
/// (relay агента слушает тот же порт на VM). Возвращает непolling-дубликат
/// для хранения порта в рантайме. Ошибка сервера проброса (акцепт-цикл
/// слушателя) уходит репортёру — задача умерла, но не по остановке
/// (остановка гасит задачи abort'ом без доклада).
#[allow(clippy::too_many_arguments)]
fn spawn_forward(
    tasks: &mut JoinSet<()>,
    listener: StdTcpListener,
    vm_ip: Ipv4Addr,
    port: u16,
    id: &str,
    serve: RelayServe,
    reporter: mpsc::UnboundedSender<RelayDeath>,
) -> Result<StdTcpListener, String> {
    // На Windows accept на дубликате, зарегистрированном в Tokio, может
    // не получать уведомления: соединение висит в backlog без handshake.
    // Поэтому в Tokio передаём исходный сокет, а try_clone оставляем только
    // для local_addr и удержания резерва; порт занят, пока жив любой хендл.
    let reserved = listener
        .try_clone()
        .map_err(|e| format!("не удалось клонировать слушателя порта {port}: {e}"))?;
    let listener = TcpListener::from_std(listener)
        .map_err(|e| format!("не удалось зарегистрировать слушателя порта {port}: {e}"))?;
    let target = TargetAddr::Ip(SocketAddr::new(IpAddr::V4(vm_ip), port));
    let id = id.to_string();
    tasks.spawn(async move {
        if let Err(error) = serve(listener, target).await {
            tracing::warn!(port, %error, "сервер проброса остановлен");
            let _ = reporter.send(RelayDeath {
                id,
                reason: format!("релей 127.0.0.1:{port} остановлен: {error}"),
            });
        }
    });
    Ok(reserved)
}

/// Ошибка агента в виде причины неудачи старта.
fn agent_error(code: String, message: String) -> String {
    format!("{code}: {message}")
}

/// Неожиданный (не ошибочный) ответ агента на `Up`.
fn unexpected_reply(reply: &AgentReply) -> String {
    format!("неожиданный ответ агента на Up: {reply:?}")
}

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;
    use std::net::SocketAddr;
    use std::sync::{Arc, Mutex};

    use bottle_core::frame::{decode_frame, encode_frame, LengthJsonCodec};
    use bottle_core::ipc::{BottleState, CliReply, FullProfile, GuiReply, GuiRequest};
    use bottle_core::profile::{BottleKind, ExposeConfig, ForwardSpec, TunnelProtocol, VpnConfig};
    use bottle_core::protocol::{err, AgentReply, AgentRequest, UpArgs, PROTOCOL_VERSION};
    use bytes::BytesMut;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::tcp::OwnedWriteHalf;
    use tokio::net::{TcpListener, TcpStream};
    use tokio_stream::StreamExt;
    use tokio_util::codec::{Encoder, FramedRead};

    use super::*;
    use crate::error::DaemonError;

    /// env-профиль с автоподбором портов (конфиг — путь до save).
    fn env_profile(id: &str, config: &str) -> BottleProfile {
        BottleProfile {
            id: id.to_string(),
            name: format!("Бутылка {id}"),
            kind: BottleKind::Env,
            vpn: VpnConfig::Env {
                protocol: TunnelProtocol::WireGuard,
                config: config.to_string(),
                otp: false,
            },
            expose: ExposeConfig {
                socks5: 0,
                forwards: vec![ForwardSpec {
                    listen: 0,
                    target: "10.20.30.15:3389".to_string(),
                }],
                dns: Some("10.20.30.1".parse().unwrap()),
                launch: None,
            },
        }
    }

    /// Host-профиль (M1 его не поднимает).
    fn host_profile(id: &str) -> BottleProfile {
        BottleProfile {
            id: id.to_string(),
            name: format!("Хост {id}"),
            kind: BottleKind::Host,
            vpn: VpnConfig::Host {
                client: r"C:\Program Files\Vendor\vpn.exe".to_string(),
                args: Some("connect office".to_string()),
                endpoints: vec!["vpn.example.com".to_string()],
                interface: None,
            },
            expose: ExposeConfig {
                socks5: 0,
                forwards: Vec::new(),
                dns: None,
                launch: None,
            },
        }
    }

    /// Реестр с одним профилем: конфиг env-профиля — текстом
    /// (`wg-office-a`), кредов нет (0.3: профили живут в памяти демона).
    fn registry_with(profile: &BottleProfile) -> SharedRegistry {
        let registry = crate::registry::Registry::new_shared();
        registry
            .write()
            .expect("реестр")
            .upsert(full_profile_of(profile, None));
        registry
    }

    /// FullProfile из BottleProfile: конфиг env — текстом, креды —
    /// параметром (OpenVPN-тесты кладут сохранённые креды).
    fn full_profile_of(
        profile: &BottleProfile,
        credentials: Option<VpnCredentials>,
    ) -> FullProfile {
        FullProfile {
            profile: profile.clone(),
            config_text: match &profile.vpn {
                VpnConfig::Env { .. } => Some("wg-office-a".to_string()),
                VpnConfig::Host { .. } => None,
            },
            credentials,
        }
    }

    /// Свободный порт на `127.0.0.1` (bind `:0` → номер → drop). Крошечное
    /// окно между drop и использованием допускается — тот же паттерн, что
    /// в проверках освобождения портов.
    fn free_host_port() -> u16 {
        let probe = std::net::TcpListener::bind("127.0.0.1:0").expect("bind :0");
        let port = probe.local_addr().expect("local_addr").port();
        drop(probe);
        port
    }

    /// Поведение фейк-агента на очередной `Up`.
    #[derive(Clone)]
    enum UpBehavior {
        /// Всегда `Ready` (подняв relay на «vm_ip»).
        Ready,
        /// Первый `Up` — `Error{PORT_BUSY}`, дальше `Ready`.
        PortBusyOnce,
        /// Всегда `Error{PORT_BUSY}` (конфликт не устраняется повтором).
        PortBusyAlways,
        /// Всегда `Error{TUNNEL_FAILED}` с сообщением.
        TunnelFailed(String),
        /// Первый `Up` отвечает `Ready` с задержкой (моделирует долгий
        /// handshake туннеля для гонок stop/restart во время старта),
        /// остальные — сразу.
        DelayedFirstUp(Duration),
        /// Гонка «бутылка-призрак» (Finding 2 ревью): `Up`-ы
        /// обслуживаются строго по очереди (как сессии настоящего
        /// агента) через общий гейт, первый — `Ready` с задержкой
        /// (долгий handshake), а `Up` для id, уже зарегистрированного
        /// в live-реестре, — `Error{ALREADY_UP}` (барьер настоящего
        /// агента: поколение живой бутылки не перезаписывается).
        /// Поздний `Ready` проигравшего регистрирует его бутылку
        /// раньше, чем `Up` победителя дойдёт до барьера.
        DelayedFirstUpBarrier(Duration),
    }

    /// Релеи фейк-агента по (id, instance-поколению) `Up`.
    type FakeRelays = HashMap<(String, u64), Vec<tokio::task::JoinHandle<()>>>;

    /// Журнал фейк-агента: полученные `Up`/`Down` и живые relay.
    #[derive(Clone, Default)]
    struct AgentJournal {
        ups: Arc<Mutex<Vec<UpArgs>>>,
        downs: Arc<Mutex<Vec<(String, u64)>>>,
        /// Релеи по (id, instance-поколению) — как handle живой бутылки
        /// настоящего агента: `Down` совпавшего поколения разбирает
        /// релеи только этой бутылки (накапливаются, а не заменяются:
        /// при гонке рестарта поздний `Ready` проигравшего не должен
        /// гасить релеи живого победителя).
        relays: Arc<Mutex<FakeRelays>>,
        /// Живые бутылки по протоколу v2: id → instance-поколение `Up`,
        /// создавшего бутылку. Регистрируются при ответе `Ready` (как
        /// в настоящем агенте — реестр до ответа), `Down` проверяет
        /// поколение: чужое → `STALE_INSTANCE`, бутылка не трогается.
        live: Arc<Mutex<HashMap<String, u64>>>,
        /// Имитация завершившегося VPN-процесса при живом control-агенте.
        dead_tunnels: Arc<Mutex<std::collections::HashSet<String>>>,
        /// Гейт сериализации `Up`-ов (модель последовательного агента
        /// для [`UpBehavior::DelayedFirstUpBarrier`]).
        up_gate: Arc<tokio::sync::Mutex<()>>,
        /// Счётчик alive-проб демона (`Status` без id) — пин
        /// «не будить WSL без активных бутылок» (M3-бэклог).
        probes: Arc<std::sync::atomic::AtomicUsize>,
        /// Appliance, принудительно завершённые после неподтверждённого Down.
        terminations: Arc<Mutex<Vec<TunnelProtocol>>>,
        /// Гейт ответа на `Down`: тест держит лок — агент паркуется
        /// ДО ответа (таймлайн «пользовательский stop между stop и
        /// start восстановления», M3-бэклог).
        down_gate: Arc<tokio::sync::Mutex<()>>,
    }

    impl AgentJournal {
        fn ups(&self) -> Vec<UpArgs> {
            self.ups.lock().unwrap().clone()
        }

        /// Число alive-проб (`Status` без id) с момента сброса.
        fn probes(&self) -> usize {
            self.probes.load(std::sync::atomic::Ordering::SeqCst)
        }

        fn reset_probes(&self) {
            self.probes.store(0, std::sync::atomic::Ordering::SeqCst)
        }

        fn downs(&self) -> Vec<(String, u64)> {
            self.downs.lock().unwrap().clone()
        }

        fn remember_relays(
            &self,
            id: &str,
            instance: u64,
            handles: Vec<tokio::task::JoinHandle<()>>,
        ) {
            self.relays
                .lock()
                .unwrap()
                .entry((id.to_string(), instance))
                .or_default()
                .extend(handles);
        }

        fn drop_relays(&self, id: &str, instance: u64) {
            if let Some(handles) = self
                .relays
                .lock()
                .unwrap()
                .remove(&(id.to_string(), instance))
            {
                for handle in handles {
                    handle.abort();
                }
            }
        }

        /// «Смерть VM»: гасит ВСЕ релеи и реестр бутылок — модель
        /// рестарта аплаенса для таймлайнов живучести (T11).
        fn drop_everything(&self) {
            let mut relays = self.relays.lock().unwrap();
            for handles in relays.values_mut() {
                for handle in handles.iter() {
                    handle.abort();
                }
            }
            relays.clear();
            self.live.lock().unwrap().clear();
            self.dead_tunnels.lock().unwrap().clear();
        }

        fn kill_tunnel(&self, id: &str) {
            self.dead_tunnels.lock().unwrap().insert(id.to_string());
        }
    }

    /// In-process фейк-агент: control-сервер на кадрах `bottle_core::frame`
    /// (последовательные соединения демона), после `Ready` поднимает relay
    /// на «vm_ip»: SOCKS5-эхо на socks5-порту, обычное эхо на портах
    /// пробросов. Протокол v2: помнит instance-поколение каждого `Up`
    /// (журнал `live`), `Down` чужого поколения → `STALE_INSTANCE`
    /// без разбора relay.
    ///
    /// От настоящего агента отличается конкурентностью: сессии
    /// обслуживаются параллельно (настоящий — по одной), поэтому при
    /// гонке наложившихся `Up` поздний `Ready` проигравшего перезапишет
    /// поколение в `live` — тестам менеджера это не важно, релеи
    /// накапливаются по поколениям и гасятся только `Down` своего
    /// поколения. Последовательность `Up`-ов и барьер живого id
    /// (как в настоящем агенте) моделирует
    /// [`UpBehavior::DelayedFirstUpBarrier`].
    ///
    /// «vm_ip» — реальный локальный IPv4 хоста: адреса 127.0.0.2+ (весь
    /// 127/8) доступны для bind только на Linux, macOS/Windows требуют
    /// явного алиаса на loopback-интерфейсе. LAN-адрес не совпадает
    /// с 127.0.0.1, на котором демон держит свои слушатели, поэтому
    /// `serve_forward` не зацикливается сам на себе; параллельные тесты
    /// не конфликтуют relay-портами: порт резервирует демон на 127.0.0.1,
    /// и он уникален в пределах процесса.
    #[derive(Clone)]
    struct FakeAgent {
        addr: SocketAddr,
        journal: AgentJournal,
        /// Жив ли агент (переключатель таймлайнов живучести T11):
        /// «мёртвый» агент не обслуживает соединения, его релеи и реестр
        /// бутылок снесены (рестарт VM).
        alive: Arc<std::sync::atomic::AtomicBool>,
    }

    impl FakeAgent {
        async fn spawn(behavior: UpBehavior) -> FakeAgent {
            let vm_ip = local_ipv4();
            let listener = TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind control");
            let addr = listener.local_addr().expect("local_addr");
            let journal = AgentJournal::default();
            let alive = Arc::new(std::sync::atomic::AtomicBool::new(true));
            tokio::spawn(run_agent(
                listener,
                vm_ip,
                behavior,
                journal.clone(),
                Arc::clone(&alive),
            ));
            FakeAgent {
                addr,
                journal,
                alive,
            }
        }

        /// Убивает агента: соединения отвергаются, релеи и реестр
        /// бутылок сносятся (модель `wsl --shutdown`).
        fn kill(&self) {
            self.alive.store(false, std::sync::atomic::Ordering::SeqCst);
            self.journal.drop_everything();
        }

        /// Разрывает только control-канал: VPN-процессы, релеи и реестр
        /// бутылок остаются живы (краткий сбой связи без рестарта VM).
        fn suspend_control(&self) {
            self.alive.store(false, std::sync::atomic::Ordering::SeqCst);
        }

        /// Восстанавливает control-канал агента. После `kill` реестр остаётся
        /// пустым (рестарт VM), после `suspend_control` — сохраняет живые Up.
        fn resurrect(&self) {
            self.alive.store(true, std::sync::atomic::Ordering::SeqCst);
        }

        fn is_alive(&self) -> bool {
            self.alive.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    /// Локальный IPv4 хоста (адрес интерфейса маршрута по умолчанию).
    ///
    /// UDP-`connect` ничего не отправляет — ядро лишь выбирает интерфейс
    /// по таблице маршрутизации, после чего `local_addr` даёт его адрес.
    fn local_ipv4() -> Ipv4Addr {
        let probe = std::net::UdpSocket::bind("0.0.0.0:0").expect("udp bind");
        probe
            .connect("8.8.8.8:80")
            .expect("маршрут по умолчанию есть в тестовом окружении");
        match probe.local_addr().expect("udp local_addr") {
            SocketAddr::V4(addr) => *addr.ip(),
            SocketAddr::V6(addr) => panic!("маршрут по умолчанию без IPv4: {addr}"),
        }
    }

    #[async_trait]
    impl AgentConnect for FakeAgent {
        async fn connect(&self) -> Result<ApplianceHandle, DaemonError> {
            if !self.is_alive() {
                return Err(DaemonError::Appliance(
                    "фейк-агент недоступен (умер по сценарию теста)".to_string(),
                ));
            }
            let mut stream = TcpStream::connect(self.addr)
                .await
                .map_err(|e| DaemonError::Appliance(format!("фейк-агент недоступен: {e}")))?;
            stream.set_nodelay(true).expect("nodelay");
            let vm_ip = client_handshake(&mut stream).await?;
            Ok(ApplianceHandle::wrap(vm_ip, stream))
        }

        async fn alive(&self) -> bool {
            match self.connect().await {
                Ok(mut handle) => handle.alive().await,
                Err(_) => false,
            }
        }

        async fn terminate_for(&self, protocol: TunnelProtocol) -> Result<(), DaemonError> {
            self.journal.terminations.lock().unwrap().push(protocol);
            Ok(())
        }
    }

    /// `Hello` → `HelloAck` на «сыром» потоке; возвращает vm_ip из ответа.
    /// Обрыв до ответа — ошибка, не паника: агент может умереть между
    /// принятием соединения и handshake (таймлайны живучести T11) —
    /// демону это обычный «аплаенс недоступен».
    async fn client_handshake(stream: &mut TcpStream) -> Result<Ipv4Addr, DaemonError> {
        let hello = AgentRequest::Hello {
            version: PROTOCOL_VERSION,
            token: "test-token".to_string(),
        };
        stream
            .write_all(&encode_frame(&hello))
            .await
            .map_err(|e| DaemonError::Appliance(format!("фейк-агент: отправка Hello: {e}")))?;

        let mut buf = BytesMut::new();
        loop {
            if let Some(reply) = decode_frame(&mut buf).expect("кадр HelloAck") {
                let AgentReply::HelloAck { vm_ip, .. } = reply else {
                    return Err(DaemonError::Appliance(format!(
                        "ожидали HelloAck, получили {reply:?}"
                    )));
                };
                return Ok(vm_ip);
            }
            let n = stream
                .read_buf(&mut buf)
                .await
                .map_err(|e| DaemonError::Appliance(format!("фейк-агент: чтение HelloAck: {e}")))?;
            if n == 0 {
                return Err(DaemonError::Appliance(
                    "фейк-агент закрыл соединение до HelloAck (умер по сценарию)".to_string(),
                ));
            }
        }
    }

    /// Принимает соединения демона; сессии обслуживаются конкурентно.
    /// Мёртвый агент (T11) закрывает соединения без handshake.
    async fn run_agent(
        listener: TcpListener,
        vm_ip: Ipv4Addr,
        behavior: UpBehavior,
        journal: AgentJournal,
        alive: Arc<std::sync::atomic::AtomicBool>,
    ) {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            if !alive.load(std::sync::atomic::Ordering::SeqCst) {
                drop(stream); // соединение встречено мёртвым агентом
                continue;
            }
            let behavior = behavior.clone();
            let journal = journal.clone();
            tokio::spawn(async move {
                serve_control_session(stream, vm_ip, behavior, journal).await;
            });
        }
    }

    /// Одна control-сессия: handshake, затем request-response.
    async fn serve_control_session(
        stream: TcpStream,
        vm_ip: Ipv4Addr,
        behavior: UpBehavior,
        journal: AgentJournal,
    ) {
        let (read_half, mut write_half) = stream.into_split();
        let mut reader = FramedRead::new(read_half, LengthJsonCodec::<AgentRequest>::new());
        let mut codec = LengthJsonCodec::<AgentReply>::new();

        let Some(Ok(AgentRequest::Hello { version, .. })) = reader.next().await else {
            return; // демону нечего делать без handshake
        };
        assert_eq!(version, PROTOCOL_VERSION, "демон шлёт текущую версию");
        send_frame(
            &mut write_half,
            &mut codec,
            AgentReply::HelloAck {
                version: PROTOCOL_VERSION,
                appliance_version: "0.1.0-test".to_string(),
                vm_ip,
            },
        )
        .await;

        while let Some(Ok(request)) = reader.next().await {
            let reply = match request {
                AgentRequest::Up(args) => up_reply(args, &behavior, &journal, vm_ip).await,
                AgentRequest::Down { id, instance } => {
                    // Тестовый гейт (см. AgentJournal::down_gate).
                    let _held = journal.down_gate.lock().await;
                    down_reply(id, instance, &journal)
                }
                AgentRequest::Status { id: None } => {
                    journal
                        .probes
                        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let ids: Vec<String> = journal.live.lock().unwrap().keys().cloned().collect();
                    AgentReply::Status {
                        bottles: ids
                            .into_iter()
                            .map(|id| {
                                let dead = journal.dead_tunnels.lock().unwrap().contains(&id);
                                BottleStatusInfo {
                                    id,
                                    state: if dead { "down" } else { "up" }.to_string(),
                                    detail: dead.then(|| "процесс туннеля завершился".to_string()),
                                }
                            })
                            .collect(),
                    }
                }
                AgentRequest::Status { .. } => AgentReply::Status {
                    bottles: Vec::new(),
                },
                AgentRequest::Shutdown => AgentReply::Ok,
                AgentRequest::SubmitOtp { .. }
                | AgentRequest::CancelOtp { .. }
                | AgentRequest::PollOtp { .. } => AgentReply::Ok,
                AgentRequest::Hello { .. } => AgentReply::Error {
                    code: err::BAD_REQUEST.to_string(),
                    message: "повторный Hello".to_string(),
                },
            };
            send_frame(&mut write_half, &mut codec, reply).await;
        }
    }

    /// Ответ на `Down` по семантике протокола v2: бутылки нет —
    /// `NOT_FOUND`; чужое поколение — `STALE_INSTANCE`, бутылка и relay
    /// живы; своё поколение — разбор relay и `Ok`.
    fn down_reply(id: String, instance: u64, journal: &AgentJournal) -> AgentReply {
        journal.downs.lock().unwrap().push((id.clone(), instance));
        let owned = journal.live.lock().unwrap().get(&id).copied();
        match owned {
            None => AgentReply::Error {
                code: err::NOT_FOUND.to_string(),
                message: format!("бутылка {id} не найдена"),
            },
            Some(live_instance) if live_instance != instance => AgentReply::Error {
                code: err::STALE_INSTANCE.to_string(),
                message: format!(
                    "бутылка {id} принадлежит поколению {live_instance}, запрос — {instance}; \
                     бутылка не тронута"
                ),
            },
            Some(_) => {
                journal.live.lock().unwrap().remove(&id);
                journal.drop_relays(&id, instance);
                AgentReply::Ok
            }
        }
    }

    /// Ответ на `Up` по сценарию; relay поднимаются до ответа `Ready`
    /// (как настоящий агент — спека §7.1, шаг 5).
    async fn up_reply(
        args: UpArgs,
        behavior: &UpBehavior,
        journal: &AgentJournal,
        vm_ip: Ipv4Addr,
    ) -> AgentReply {
        let attempt = {
            let mut ups = journal.ups.lock().unwrap();
            ups.push(args.clone());
            ups.len()
        };
        let ready = || async {
            let mut handles = vec![spawn_socks_relay(vm_ip, args.socks5_port).await];
            for forward in &args.forwards {
                handles.push(spawn_echo_relay(vm_ip, forward.port).await);
            }
            journal.remember_relays(&args.id, args.instance, handles);
            // Бутылка регистрируется до ответа Ready — как в настоящем
            // агенте (реестр Bottles пополняется перед Ready).
            journal.dead_tunnels.lock().unwrap().remove(&args.id);
            journal
                .live
                .lock()
                .unwrap()
                .insert(args.id.clone(), args.instance);
            AgentReply::Ready {
                id: args.id.clone(),
            }
        };
        match behavior {
            UpBehavior::Ready => ready().await,
            UpBehavior::PortBusyOnce if attempt == 1 => AgentReply::Error {
                code: err::PORT_BUSY.to_string(),
                message: "порт занят внутри аплаенса".to_string(),
            },
            UpBehavior::PortBusyOnce => ready().await,
            UpBehavior::PortBusyAlways => AgentReply::Error {
                code: err::PORT_BUSY.to_string(),
                message: "порт занят внутри аплаенса".to_string(),
            },
            UpBehavior::TunnelFailed(message) => AgentReply::Error {
                code: err::TUNNEL_FAILED.to_string(),
                message: message.clone(),
            },
            UpBehavior::DelayedFirstUp(delay) => {
                if attempt == 1 {
                    tokio::time::sleep(*delay).await;
                }
                ready().await
            }
            UpBehavior::DelayedFirstUpBarrier(delay) => {
                // Строгая очередь `Up`-ов: первый занимает гейт на время
                // «handshake туннеля», следующий ждёт и приходит к
                // барьеру уже после регистрации предыдущего.
                let _gate = journal.up_gate.lock().await;
                if journal.live.lock().unwrap().contains_key(&args.id) {
                    return AgentReply::Error {
                        code: err::ALREADY_UP.to_string(),
                        message: format!("бутылка {} уже поднята", args.id),
                    };
                }
                if attempt == 1 {
                    tokio::time::sleep(*delay).await;
                }
                ready().await
            }
        }
    }

    /// SOCKS5-relay: greeting `\x05\x01\x00` → `\x05\x00`, дальше эхо.
    async fn spawn_socks_relay(vm_ip: Ipv4Addr, port: u16) -> tokio::task::JoinHandle<()> {
        let listener = TcpListener::bind((vm_ip, port))
            .await
            .expect("bind socks relay");
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut greeting = [0u8; 3];
                    if sock.read_exact(&mut greeting).await.is_err() {
                        return;
                    }
                    assert_eq!(&greeting, b"\x05\x01\x00", "SOCKS5 greeting клиента");
                    if sock.write_all(b"\x05\x00").await.is_err() {
                        return;
                    }
                    echo_loop(&mut sock).await;
                });
            }
        })
    }

    /// Эхо-relay проброса: возвращает полученные байты.
    async fn spawn_echo_relay(vm_ip: Ipv4Addr, port: u16) -> tokio::task::JoinHandle<()> {
        let listener = TcpListener::bind((vm_ip, port))
            .await
            .expect("bind echo relay");
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                tokio::spawn(async move {
                    echo_loop(&mut sock).await;
                });
            }
        })
    }

    async fn echo_loop(sock: &mut TcpStream) {
        let mut buf = [0u8; 1024];
        loop {
            match sock.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if sock.write_all(&buf[..n]).await.is_err() {
                        break;
                    }
                }
            }
        }
    }

    /// Кадрует и отправляет ответ фейк-агента.
    async fn send_frame(
        write_half: &mut OwnedWriteHalf,
        codec: &mut LengthJsonCodec<AgentReply>,
        reply: AgentReply,
    ) {
        let mut buf = BytesMut::new();
        codec.encode(reply, &mut buf).expect("кодирование ответа");
        write_half.write_all(&buf).await.expect("отправка ответа");
    }

    /// Менеджер над реестром и фейк-агентом; `data_root` — каталог
    /// файла поколения (generation-seed).
    fn manager_with(
        registry: &SharedRegistry,
        data_root: &std::path::Path,
        fake: FakeAgent,
    ) -> Arc<BottleManager> {
        Arc::new(BottleManager::new(
            registry.clone(),
            data_root.to_path_buf(),
            Arc::new(fake),
        ))
    }

    async fn otp_manager(data_root: &std::path::Path) -> Arc<BottleManager> {
        let profile = env_profile("office-a", "wg.conf");
        let registry = registry_with(&profile);
        let fake = FakeAgent::spawn(UpBehavior::Ready).await;
        manager_with(&registry, data_root, fake)
    }

    async fn wait_pending_otp(manager: &BottleManager, id: &str, request_id: u64) {
        for _ in 0..100 {
            if manager
                .pending_otp
                .lock()
                .await
                .contains_key(&(id.to_string(), request_id))
            {
                return;
            }
            tokio::task::yield_now().await;
        }
        panic!("ожидание одноразового кода не зарегистрировано");
    }

    #[tokio::test]
    async fn appliance_probe_performs_hello_and_remembers_version_without_up() {
        let data = tempfile::tempdir().unwrap();
        let registry = registry_with(&env_profile("office-a", "wg.conf"));
        let fake = FakeAgent::spawn(UpBehavior::Ready).await;
        let manager = manager_with(&registry, data.path(), fake.clone());
        assert_eq!(manager.appliance_version().await, None);

        let version = manager.probe_appliance().await.expect("Hello прошёл");

        assert_eq!(version, "0.1.0-test");
        assert_eq!(
            manager.appliance_version().await.as_deref(),
            Some(version.as_str())
        );
        assert!(
            fake.journal.live.lock().unwrap().is_empty(),
            "probe не создаёт бутылку"
        );
    }

    #[tokio::test]
    async fn otp_submit_is_correlated_and_allows_text_response() {
        let data = tempfile::tempdir().unwrap();
        let manager = otp_manager(data.path()).await;
        let waiting = Arc::clone(&manager);
        let task = tokio::spawn(async move {
            waiting
                .await_otp("office-a", 41, "Введите ответ".to_string())
                .await
        });
        wait_pending_otp(&manager, "office-a", 41).await;

        assert!(manager
            .submit_otp("office-a", 42, OtpCode::new("wrong-request".to_string()))
            .await
            .is_err());
        assert!(!task.is_finished(), "чужой request_id не закрывает окно");
        manager
            .submit_otp(
                "office-a",
                41,
                OtpCode::new("response-with-text".to_string()),
            )
            .await
            .unwrap();

        let code = task.await.unwrap().unwrap();
        assert_eq!(code.expose(), "response-with-text");
        assert!(manager
            .pending_otp
            .lock()
            .await
            .get(&("office-a".to_string(), 41))
            .is_some_and(|pending| pending.response.is_none()));
        assert!(
            manager.otp_snapshot().await.is_empty(),
            "отвеченный challenge не должен повторно открываться у новой подписки"
        );
        assert!(
            manager
                .register_otp("office-a", 41, "Дубликат".to_string())
                .await
                .is_err(),
            "in-flight challenge не должен регистрироваться повторно"
        );
        manager.finish_otp("office-a", 41).await;
        assert!(manager.pending_otp.lock().await.is_empty());
    }

    #[tokio::test]
    async fn otp_cancel_wakes_waiter_without_a_code() {
        let data = tempfile::tempdir().unwrap();
        let manager = otp_manager(data.path()).await;
        let waiting = Arc::clone(&manager);
        let task = tokio::spawn(async move {
            waiting
                .await_otp("office-a", 7, "Введите код".to_string())
                .await
        });
        wait_pending_otp(&manager, "office-a", 7).await;

        manager.cancel_otp("office-a", 7).await.unwrap();
        let error = task.await.unwrap().unwrap_err();
        assert!(error.contains("отменён"), "{error}");
        manager.finish_otp("office-a", 7).await;
        assert!(manager.pending_otp.lock().await.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn otp_wait_has_a_timeout_and_cleans_pending_state() {
        let data = tempfile::tempdir().unwrap();
        let manager = otp_manager(data.path()).await;
        let waiting = Arc::clone(&manager);
        let task = tokio::spawn(async move {
            waiting
                .await_otp("office-a", 9, "Введите код".to_string())
                .await
        });
        wait_pending_otp(&manager, "office-a", 9).await;

        tokio::time::advance(OTP_RESPONSE_TIMEOUT).await;
        let error = task.await.unwrap().unwrap_err();
        assert!(error.contains("истекло"), "{error}");
        assert!(manager.cancel_otp("office-a", 9).await.is_err());
        manager.finish_otp("office-a", 9).await;
        assert!(manager.pending_otp.lock().await.is_empty());
    }

    /// Менеджер над реестром и фейк-агентом с инъекциями живучести
    /// (сжатый бэкофф reconnect для таймлайнов health-цикла).
    fn manager_with_timing(
        registry: &SharedRegistry,
        data_root: &std::path::Path,
        fake: FakeAgent,
        timing: ResilienceTiming,
    ) -> Arc<BottleManager> {
        Arc::new(
            BottleManager::new(registry.clone(), data_root.to_path_buf(), Arc::new(fake))
                .with_resilience_timing(timing),
        )
    }

    /// Читает seed запуска из `generation-seed` корня данных.
    fn read_generation_seed(data_root: &std::path::Path) -> u64 {
        let text =
            std::fs::read_to_string(data_root.join("generation-seed")).expect("файл поколения");
        text.trim().parse().expect("seed — десятичное u64")
    }

    /// Рантайм-состояние бутылки `id` из status (одна должна быть).
    async fn runtime_of(manager: &BottleManager, id: &str) -> RuntimeState {
        manager
            .status()
            .await
            .into_iter()
            .find(|b| b.id == id)
            .unwrap_or_else(|| panic!("нет бутылки {id} в status"))
    }

    /// Крутится до состояния, удовлетворяющего `want` (реальный дедлайн
    /// 5 с, шаг 5 мс) — для таймлайнов фонового health-цикла. Отсутствие
    /// бутылки в status — не ошибка: между teardown и пере-подъёмом
    /// восстановления записи нет (транзитное окно).
    async fn wait_state(
        manager: &BottleManager,
        id: &str,
        want: fn(&BottleState) -> bool,
        what: &str,
    ) -> RuntimeState {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(state) = manager.status().await.into_iter().find(|b| b.id == id) {
                if want(&state.state) {
                    return state;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "не дождались: {what}; текущее состояние: {:?}",
                    state.state
                );
            } else {
                assert!(
                    std::time::Instant::now() < deadline,
                    "не дождались: {what}; бутылки {id} нет в status"
                );
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    fn is_up(state: &BottleState) -> bool {
        matches!(state, BottleState::Up)
    }

    fn is_degraded_by_agent(state: &BottleState) -> bool {
        matches!(
            state,
            BottleState::Degraded { reason } if reason.contains("агент аплаенса не отвечает")
        )
    }

    #[tokio::test]
    async fn start_answers_ready_socks5_works_and_status_is_up() {
        let data = tempfile::tempdir().unwrap();
        let registry = registry_with(&env_profile("office-a", "ignored-by-save.conf"));
        let fake = FakeAgent::spawn(UpBehavior::Ready).await;
        let manager = manager_with(&registry, data.path(), fake.clone());

        let reply = manager.start("office-a").await.expect("start ок");
        assert_eq!(
            reply,
            CliReply::Started {
                id: "office-a".into()
            }
        );

        // Статус: одна бутылка, up, порты назначены из динамического диапазона.
        let bottles = manager.status().await;
        assert_eq!(bottles.len(), 1, "{bottles:?}");
        let rt = &bottles[0];
        assert_eq!(rt.id, "office-a");
        assert!(matches!(rt.state, BottleState::Up), "{:?}", rt.state);
        let socks5 = rt.socks5.expect("порт socks5 назначен");
        assert!(
            (PORT_DYNAMIC_MIN..=PORT_DYNAMIC_MAX).contains(&socks5),
            "socks5 {socks5} из динамического диапазона"
        );
        assert_eq!(rt.forwards.len(), 1);
        assert_eq!(rt.forwards[0].target, "10.20.30.15:3389");
        assert!(
            (PORT_DYNAMIC_MIN..=PORT_DYNAMIC_MAX).contains(&rt.forwards[0].port),
            "порт проброса из динамического диапазона"
        );

        // SOCKS5 через слушатель демона: greeting проходит, данные до эха.
        let mut sock = TcpStream::connect(("127.0.0.1", socks5))
            .await
            .expect("подключение к socks5 демона");
        sock.write_all(b"\x05\x01\x00").await.expect("greeting");
        let mut method = [0u8; 2];
        sock.read_exact(&mut method).await.expect("выбор метода");
        assert_eq!(&method, b"\x05\x00", "эхо за туннелем ответило no-auth");
        sock.write_all(b"ping").await.expect("данные");
        let mut echoed = [0u8; 4];
        tokio::time::timeout(Duration::from_secs(5), sock.read_exact(&mut echoed))
            .await
            .expect("эхо в пределах тайм-аута")
            .expect("чтение эха");
        assert_eq!(&echoed, b"ping");

        // Агент получил ровно один Up с содержимым конфига, конкретными
        // портами (socks5_port=0 не отправляется — см. T11) и
        // instance-поколением старта: старшие биты — seed запуска из
        // generation-seed, младшие — счётчик (первый start — 0).
        let ups = fake.journal.ups();
        assert_eq!(ups.len(), 1);
        assert_eq!(ups[0].id, "office-a");
        assert_eq!(ups[0].protocol, TunnelProtocol::WireGuard);
        assert_eq!(ups[0].config, "wg-office-a", "конфиг передан содержимым");
        assert_eq!(ups[0].dns, Some("10.20.30.1".parse().unwrap()));
        assert_ne!(ups[0].socks5_port, 0, "нулевые порты не отправляются");
        assert_ne!(ups[0].forwards[0].port, 0, "нулевые порты не отправляются");
        let seed = read_generation_seed(data.path());
        assert_eq!(
            ups[0].instance,
            seed << 20,
            "Up несёт персистентное instance-поколение"
        );
    }

    /// OpenVPN-профиль с голым `auth-user-pass` (0.3): start без
    /// сохранённых кредов — понятная ошибка ДО обращения к аплаенсу
    /// (ни одного Up, бутылка не помечается failed) с подсказкой
    /// «Логин и пароль»; креды лежат в реестре (их прислал GUI из
    /// зашифрованной БД) — старт обычный, Up несёт логин/пароль и
    /// текст конфига из реестра.
    #[tokio::test]
    async fn openvpn_auth_user_pass_uses_registry_credentials() {
        const CONFIG: &str = "client\nauth-user-pass\nremote vpn.example 443\n";
        let data = tempfile::tempdir().unwrap();
        let mut profile = env_profile("yorus-new", "yorus.conf");
        profile.vpn = VpnConfig::Env {
            protocol: TunnelProtocol::OpenVpn,
            config: "yorus.conf".to_string(),
            otp: false,
        };
        let registry = crate::registry::Registry::new_shared();
        registry.write().expect("реестр").upsert(FullProfile {
            profile: profile.clone(),
            config_text: Some(CONFIG.to_string()),
            credentials: None,
        });

        let fake = FakeAgent::spawn(UpBehavior::Ready).await;
        let manager = manager_with(&registry, data.path(), fake.clone());

        // Без сохранённых кредов: ошибка с подсказкой, аплаенс не дёргается.
        let reply = manager.start("yorus-new").await.expect("ответ, не сбой");
        let CliReply::Error { message } = reply else {
            panic!("ожидали Error, получили {reply:?}");
        };
        assert!(
            message.contains("Логин и пароль"),
            "подсказка обновить креды: {message}"
        );
        assert!(
            fake.journal.ups().is_empty(),
            "предпроверка кредов — до connect/Up"
        );
        assert!(
            manager.status().await.is_empty(),
            "бутылка не помечается failed/starting"
        );

        // GUI обновил креды (UpsertProfile): обычный старт, Up несёт
        // логин/пароль и текст конфига из реестра.
        registry.write().expect("реестр").upsert(FullProfile {
            profile,
            config_text: Some(CONFIG.to_string()),
            credentials: Some(VpnCredentials {
                username: "user@corp".to_string(),
                password: "s3cret".to_string(),
            }),
        });
        let reply = manager
            .start("yorus-new")
            .await
            .expect("start с кредами ок");
        assert_eq!(
            reply,
            CliReply::Started {
                id: "yorus-new".into()
            }
        );
        let ups = fake.journal.ups();
        assert_eq!(ups.len(), 1);
        assert_eq!(ups[0].config, CONFIG, "конфиг передан текстом из реестра");
        assert_eq!(ups[0].username.as_deref(), Some("user@corp"));
        assert_eq!(ups[0].password.as_deref(), Some("s3cret"));
    }

    /// Конфиг OpenVPN с `auth-user-pass <файл>` (не голый) кредов не
    /// требует: start идёт сразу.
    #[tokio::test]
    async fn openvpn_auth_file_form_starts_without_credentials() {
        let data = tempfile::tempdir().unwrap();
        let mut profile = env_profile("ovpn-file", "ovpn.conf");
        profile.vpn = VpnConfig::Env {
            protocol: TunnelProtocol::OpenVpn,
            config: "ovpn.conf".to_string(),
            otp: false,
        };
        let registry = crate::registry::Registry::new_shared();
        registry.write().expect("реестр").upsert(FullProfile {
            profile,
            config_text: Some("client\nauth-user-pass /etc/secret.txt\n".to_string()),
            credentials: None,
        });

        let fake = FakeAgent::spawn(UpBehavior::Ready).await;
        let manager = manager_with(&registry, data.path(), fake.clone());

        let reply = manager.start("ovpn-file").await.expect("start ок");
        assert_eq!(
            reply,
            CliReply::Started {
                id: "ovpn-file".into()
            }
        );
        assert_eq!(fake.journal.ups().len(), 1);
        assert_eq!(fake.journal.ups()[0].username, None);
    }

    /// Пустой реестр (демон ещё не получил SyncProfiles от GUI): start
    /// любого id — ошибка, называющая id и ждущий SyncProfiles реестр.
    #[tokio::test]
    async fn start_unknown_id_after_empty_sync_is_not_found() {
        let data = tempfile::tempdir().unwrap();
        let registry = crate::registry::Registry::new_shared();
        let fake = FakeAgent::spawn(UpBehavior::Ready).await;
        let manager = manager_with(&registry, data.path(), fake);

        let error = manager
            .start("ghost")
            .await
            .expect_err("пустой реестр — ошибка");
        let text = error.to_string();
        assert!(text.contains("ghost"), "назван id: {text}");
        assert!(
            text.contains("SyncProfiles"),
            "названа причина пустого реестра: {text}"
        );
        assert!(
            manager.status().await.is_empty(),
            "бутылка не появляется в статусе"
        );
    }

    /// Непустой реестр без запрошенного id — обычный «профиль не найден»
    /// (пустой реестр имеет свою, более говорящую ошибку).
    #[tokio::test]
    async fn start_unknown_id_in_nonempty_registry_is_plain_not_found() {
        let data = tempfile::tempdir().unwrap();
        let registry = registry_with(&env_profile("office-a", "wg.conf"));
        let fake = FakeAgent::spawn(UpBehavior::Ready).await;
        let manager = manager_with(&registry, data.path(), fake);

        let error = manager.start("ghost").await.expect_err("нет такого id");
        assert_eq!(error.to_string(), "профиль не найден: ghost");
    }

    #[tokio::test]
    async fn second_start_on_up_is_noop_with_single_bottle() {
        let data = tempfile::tempdir().unwrap();
        let registry = registry_with(&env_profile("office-a", "wg.conf"));
        let fake = FakeAgent::spawn(UpBehavior::Ready).await;
        let manager = manager_with(&registry, data.path(), fake.clone());

        manager.start("office-a").await.expect("первый start");
        let reply = manager
            .start("office-a")
            .await
            .expect("повторный start без ошибки");
        assert_eq!(
            reply,
            CliReply::Started {
                id: "office-a".into()
            },
            "повторный start — no-op с ответом Started"
        );

        assert_eq!(manager.status().await.len(), 1, "бутылка по-прежнему одна");
        assert_eq!(
            fake.journal.ups().len(),
            1,
            "второй Up не отправляется (RF#3)"
        );
    }

    #[tokio::test]
    async fn port_busy_reselects_ports_and_retries_up_once() {
        let data = tempfile::tempdir().unwrap();
        let registry = registry_with(&env_profile("office-a", "wg.conf"));
        let fake = FakeAgent::spawn(UpBehavior::PortBusyOnce).await;
        let manager = manager_with(&registry, data.path(), fake.clone());

        let reply = manager.start("office-a").await.expect("start после ретрая");
        assert_eq!(
            reply,
            CliReply::Started {
                id: "office-a".into()
            }
        );

        let ups = fake.journal.ups();
        assert_eq!(ups.len(), 2, "ровно один повтор Up (RF#5)");
        assert_ne!(
            ups[1].socks5_port, ups[0].socks5_port,
            "повтор идёт с другими портами"
        );
        assert_ne!(ups[1].forwards[0].port, ups[0].forwards[0].port);
        assert_eq!(
            ups[1].instance, ups[0].instance,
            "повтор Up — то же поколение старта"
        );

        // Итоговое состояние показывает порты второй попытки.
        let bottles = manager.status().await;
        assert!(matches!(bottles[0].state, BottleState::Up));
        assert_eq!(bottles[0].socks5, Some(ups[1].socks5_port));
        assert_eq!(bottles[0].forwards[0].port, ups[1].forwards[0].port);
    }

    #[tokio::test]
    async fn port_busy_retry_keeps_fixed_ports_and_replaces_dynamic() {
        let fixed_socks5 = free_host_port();
        let mut profile = env_profile("fixed-a", "wg.conf");
        // Фиксированный SOCKS5, проброс остаётся динамическим.
        profile.expose.socks5 = fixed_socks5;

        let data = tempfile::tempdir().unwrap();
        let registry = registry_with(&profile);
        let fake = FakeAgent::spawn(UpBehavior::PortBusyOnce).await;
        let manager = manager_with(&registry, data.path(), fake.clone());

        // Первый Up — PORT_BUSY; повтор сохраняет фиксированный порт
        // (без повторного bind) и перевыбирает динамический.
        let reply = manager.start("fixed-a").await.expect("start после ретрая");
        assert_eq!(
            reply,
            CliReply::Started {
                id: "fixed-a".into()
            }
        );

        let ups = fake.journal.ups();
        assert_eq!(ups.len(), 2, "ровно один повтор Up");
        assert_eq!(
            ups[1].socks5_port, ups[0].socks5_port,
            "фиксированный порт сохранён между попытками"
        );
        assert_eq!(ups[1].socks5_port, fixed_socks5);
        assert_ne!(
            ups[1].forwards[0].port, ups[0].forwards[0].port,
            "динамический порт перевыбран"
        );

        let bottles = manager.status().await;
        assert!(matches!(bottles[0].state, BottleState::Up));
        assert_eq!(bottles[0].socks5, Some(fixed_socks5));
        assert_eq!(bottles[0].forwards[0].port, ups[1].forwards[0].port);

        // Фиксированный SOCKS5 действительно обслуживается через relay агента.
        let mut sock = TcpStream::connect(("127.0.0.1", fixed_socks5))
            .await
            .expect("подключение к фиксированному socks5");
        sock.write_all(b"\x05\x01\x00").await.expect("greeting");
        let mut method = [0u8; 2];
        sock.read_exact(&mut method).await.expect("выбор метода");
        assert_eq!(&method, b"\x05\x00", "эхо за туннелем ответило no-auth");
    }

    #[tokio::test]
    async fn port_busy_on_fixed_port_reports_agent_conflict_after_retry() {
        let fixed_socks5 = free_host_port();
        let mut profile = env_profile("fixed-b", "wg.conf");
        profile.expose.socks5 = fixed_socks5;

        let data = tempfile::tempdir().unwrap();
        let registry = registry_with(&profile);
        let fake = FakeAgent::spawn(UpBehavior::PortBusyAlways).await;
        let manager = manager_with(&registry, data.path(), fake.clone());

        let reply = manager.start("fixed-b").await.expect("ответ, не сбой");
        let CliReply::Error { message } = reply else {
            panic!("ожидали Error, получили {reply:?}");
        };
        // Причиной назван конфликт на стороне агента (и порт профиля),
        // а не локальный EADDRINUSE от самого ретрая.
        assert!(message.contains("PORT_BUSY"), "код агента: {message}");
        assert!(
            message.contains(&fixed_socks5.to_string()),
            "назван фиксированный порт: {message}"
        );
        assert!(
            message.contains("на стороне агента"),
            "конфликт отнесён стороне агента: {message}"
        );
        assert!(
            !message.contains("занят (SOCKS5)"),
            "не путать с локальной занятостью порта: {message}"
        );

        // Повтор был; бутылка failed, фиксированный порт освобождён.
        assert_eq!(fake.journal.ups().len(), 2, "повтор Up выполнялся");
        let bottles = manager.status().await;
        assert!(
            matches!(&bottles[0].state, BottleState::Failed { reason } if reason.contains("PORT_BUSY")),
            "{:?}",
            bottles[0].state
        );
        drop(
            std::net::TcpListener::bind(("127.0.0.1", fixed_socks5))
                .expect("фиксированный порт свободен"),
        );
    }

    #[tokio::test]
    async fn tunnel_failure_marks_bottle_failed_and_frees_ports() {
        const REASON: &str = "туннель не поднялся: handshake timeout";
        let data = tempfile::tempdir().unwrap();
        let registry = registry_with(&env_profile("office-a", "wg.conf"));
        let fake = FakeAgent::spawn(UpBehavior::TunnelFailed(REASON.to_string())).await;
        let manager = manager_with(&registry, data.path(), fake.clone());

        let reply = manager
            .start("office-a")
            .await
            .expect("start отвечает ошибкой");
        let CliReply::Error { message } = reply else {
            panic!("ожидали Error, получили {reply:?}");
        };
        assert!(message.contains(REASON), "в сообщении причина: {message}");

        // Бутылка failed с причиной; порты освобождены.
        let bottles = manager.status().await;
        assert_eq!(bottles.len(), 1);
        assert!(
            matches!(&bottles[0].state, BottleState::Failed { reason } if reason.contains(REASON)),
            "{:?}",
            bottles[0].state
        );
        assert_eq!(bottles[0].socks5, None);

        let first = fake.journal.ups();
        assert_eq!(first.len(), 1);
        let socks5 = first[0].socks5_port;
        let forward = first[0].forwards[0].port;
        drop(std::net::TcpListener::bind(("127.0.0.1", socks5)).expect("socks5-порт свободен"));
        drop(std::net::TcpListener::bind(("127.0.0.1", forward)).expect("порт проброса свободен"));

        // Бутылки в аплаенсе нет — Down не отправляется.
        assert!(
            fake.journal.downs().is_empty(),
            "Down не нужен после ошибки Up"
        );
    }

    #[tokio::test]
    async fn stop_sends_down_closes_listeners_and_clears_status() {
        let data = tempfile::tempdir().unwrap();
        let registry = registry_with(&env_profile("office-a", "wg.conf"));
        let fake = FakeAgent::spawn(UpBehavior::Ready).await;
        let manager = manager_with(&registry, data.path(), fake.clone());

        // Stop незапущенной бутылки — no-op с предупреждением (§5.2).
        let reply = manager.stop("office-a").await.expect("stop без паники");
        assert_eq!(
            reply,
            CliReply::Stopped {
                id: "office-a".into(),
                warning: Some("не была запущена".to_string())
            }
        );

        manager.start("office-a").await.expect("start");
        let socks5 = manager.status().await[0].socks5.expect("порт назначен");

        let reply = manager.stop("office-a").await.expect("stop ок");
        assert_eq!(
            reply,
            CliReply::Stopped {
                id: "office-a".into(),
                warning: None
            }
        );

        // Агенту ушёл Down с поколением поднятой бутылки; слушатели
        // закрыты; из status бутылка исчезла.
        let instance = fake.journal.ups()[0].instance;
        assert_eq!(
            fake.journal.downs(),
            vec![("office-a".to_string(), instance)],
            "Down несёт instance-поколение"
        );
        assert!(
            TcpStream::connect(("127.0.0.1", socks5)).await.is_err(),
            "порт закрыт после stop"
        );
        assert!(manager.status().await.is_empty());
    }

    #[tokio::test]
    async fn stale_instance_down_spares_live_bottle_and_is_tolerated() {
        let data = tempfile::tempdir().unwrap();
        let registry = registry_with(&env_profile("office-a", "wg.conf"));
        let fake = FakeAgent::spawn(UpBehavior::Ready).await;
        let manager = manager_with(&registry, data.path(), fake.clone());

        manager.start("office-a").await.expect("start"); // поколение 0
        let socks5 = manager.status().await[0].socks5.expect("порт назначен");

        // Down чужого поколения: агент отвечает STALE_INSTANCE — для
        // демона это не ошибка (своя бутылка уже заменена живой чужой).
        manager
            .send_down("office-a", 999)
            .await
            .expect("STALE_INSTANCE на Down tolerated");

        // Бутылка в аплаенсе жива: relay агента по-прежнему обслуживает
        // SOCKS5 (фейк-агент не разобрал её по чужому Down).
        let mut sock = TcpStream::connect(("127.0.0.1", socks5))
            .await
            .expect("relay жив после STALE_INSTANCE");
        sock.write_all(b"\x05\x01\x00").await.expect("greeting");
        let mut method = [0u8; 2];
        sock.read_exact(&mut method).await.expect("выбор метода");
        assert_eq!(&method, b"\x05\x00", "эхо за туннелем ответило");

        // Рантайм демона не тронут; корректный stop со своим поколением
        // разбирает бутылку как обычно.
        assert_eq!(manager.status().await.len(), 1);
        let reply = manager.stop("office-a").await.expect("stop ок");
        assert_eq!(
            reply,
            CliReply::Stopped {
                id: "office-a".into(),
                warning: None
            }
        );
        assert_eq!(
            fake.journal.downs(),
            vec![
                ("office-a".to_string(), 999),
                ("office-a".to_string(), fake.journal.ups()[0].instance),
            ],
            "чужой Down затем свой Down"
        );
    }

    #[tokio::test]
    async fn restart_during_start_leaves_single_live_bottle() {
        let data = tempfile::tempdir().unwrap();
        let registry = registry_with(&env_profile("office-a", "wg.conf"));
        // Первый Up застревает в агенте на 300 мс — окно для stop+restart.
        let fake = FakeAgent::spawn(UpBehavior::DelayedFirstUp(Duration::from_millis(300))).await;
        let manager = manager_with(&registry, data.path(), fake.clone());

        let first = {
            let manager = Arc::clone(&manager);
            tokio::spawn(async move { manager.start("office-a").await })
        };
        tokio::time::sleep(Duration::from_millis(50)).await; // start1 уже в фазе Up
        manager
            .stop("office-a")
            .await
            .expect("stop во время старта");
        let reply = manager.start("office-a").await.expect("restart");
        assert_eq!(
            reply,
            CliReply::Started {
                id: "office-a".into()
            }
        );

        // Проигравший старт разбирает свои ресурсы и отвечает ошибкой.
        let reply = first.await.expect("join start1").expect("без паники");
        assert!(
            matches!(reply, CliReply::Error { .. }),
            "проигравший старт отвечает ошибкой: {reply:?}"
        );

        // Ровно одна живая бутылка; её SOCKS5 реально обслуживается.
        let bottles = manager.status().await;
        assert_eq!(bottles.len(), 1, "{bottles:?}");
        assert!(matches!(bottles[0].state, BottleState::Up));
        let ups = fake.journal.ups();
        assert_eq!(ups.len(), 2, "Up дважды: проигравший и победитель");
        assert_ne!(
            ups[0].instance, ups[1].instance,
            "рестарт — новое поколение в Up"
        );
        let socks5 = bottles[0].socks5.expect("порт назначен");
        assert_eq!(socks5, ups[1].socks5_port, "жив порт победителя");
        let mut sock = TcpStream::connect(("127.0.0.1", socks5))
            .await
            .expect("socks5 победителя жив");
        sock.write_all(b"\x05\x01\x00").await.expect("greeting");
        let mut method = [0u8; 2];
        sock.read_exact(&mut method).await.expect("выбор метода");
        assert_eq!(&method, b"\x05\x00");

        // Порты проигравшего освобождены — ни слушателей, ни задач-сирот.
        drop(
            std::net::TcpListener::bind(("127.0.0.1", ups[0].socks5_port))
                .expect("socks5 проигравшего свободен"),
        );
        drop(
            std::net::TcpListener::bind(("127.0.0.1", ups[0].forwards[0].port))
                .expect("проброс проигравшего свободен"),
        );

        // Down дважды, оба с поколением проигравшего старта: от stop
        // (бутылки в аплаенсе ещё не было — NOT_FOUND) и от teardown
        // проигравшего (Finding 2: teardown ВСЕГДА посылает Down своего
        // поколения). Бутылке-победителю они не вредит: агент опускает
        // только совпавшее поколение, релеи победителя не тронуты.
        let loser_instance = fake.journal.ups()[0].instance;
        assert_eq!(
            fake.journal.downs(),
            vec![
                ("office-a".to_string(), loser_instance),
                ("office-a".to_string(), loser_instance),
            ],
            "Down от stop и Down от teardown проигравшего, оба его поколения"
        );
    }

    /// Finding 2 (ревью): гонка stop→restart оставляет «бутылку-призрак»
    /// проигравшего старта в аплаенсе. Последовательный агент с барьером
    /// id: первый `Up` «поднимает туннель» дольше, чем идут stop+restart,
    /// и регистрирует свою бутылку к моменту, когда `Up` победителя
    /// дойдёт до барьера → победитель получает `ALREADY_UP` и падает.
    /// Teardown проигравшего обязан отправить `Down` СВОЕГО поколения и
    /// убрать призрака — иначе id заблокирован навсегда (каждый следующий
    /// старт — снова `ALREADY_UP`).
    #[tokio::test]
    async fn restart_race_loser_down_clears_ghost_bottle() {
        let data = tempfile::tempdir().unwrap();
        let registry = registry_with(&env_profile("office-a", "wg.conf"));
        // Первый Up держит гейт 300 мс («долгий handshake туннеля»):
        // Up победителя встаёт в очередь и приходит к барьеру ПОСЛЕ
        // регистрации проигравшего → ALREADY_UP.
        let fake = FakeAgent::spawn(UpBehavior::DelayedFirstUpBarrier(Duration::from_millis(
            300,
        )))
        .await;
        let manager = manager_with(&registry, data.path(), fake.clone());

        let first = {
            let manager = Arc::clone(&manager);
            tokio::spawn(async move { manager.start("office-a").await })
        };
        tokio::time::sleep(Duration::from_millis(50)).await; // start1 в фазе Up
        manager
            .stop("office-a")
            .await
            .expect("stop во время старта (Down ещё NOT_FOUND)");
        let reply = manager.start("office-a").await.expect("restart отвечает");
        let CliReply::Error { message } = reply else {
            panic!("ожидали Error (ALREADY_UP), получили {reply:?}")
        };
        assert!(
            message.contains("ALREADY_UP"),
            "победитель упёрся в призрака: {message}"
        );

        // Проигравший старт получил свой Ready, но запись в карте уже
        // чужая: teardown разбирает ресурсы и отправляет Down СВОЕГО
        // поколения — призрак снят с аплаенса.
        let reply = first.await.expect("join start1").expect("без паники");
        assert!(
            matches!(reply, CliReply::Error { .. }),
            "проигравший старт отвечает ошибкой: {reply:?}"
        );
        let loser_instance = fake.journal.ups()[0].instance;
        assert!(
            fake.journal
                .downs()
                .contains(&("office-a".to_string(), loser_instance)),
            "Down поколения проигравшего убрал призрака: {:?}",
            fake.journal.downs()
        );

        // Призрака нет — следующий старт проходит (никакого вечного
        // цикла ALREADY_UP) и бутылка реально работает.
        let reply = manager
            .start("office-a")
            .await
            .expect("start после уборки призрака");
        assert_eq!(
            reply,
            CliReply::Started {
                id: "office-a".into()
            }
        );
        let bottles = manager.status().await;
        assert_eq!(bottles.len(), 1, "{bottles:?}");
        assert!(matches!(bottles[0].state, BottleState::Up));
        let socks5 = bottles[0].socks5.expect("порт назначен");
        let mut sock = TcpStream::connect(("127.0.0.1", socks5))
            .await
            .expect("socks5 жив после уборки призрака");
        sock.write_all(b"\x05\x01\x00").await.expect("greeting");
        let mut method = [0u8; 2];
        sock.read_exact(&mut method).await.expect("выбор метода");
        assert_eq!(&method, b"\x05\x00");
    }

    #[tokio::test]
    async fn stop_during_start_tears_down_and_sends_down() {
        let data = tempfile::tempdir().unwrap();
        let registry = registry_with(&env_profile("office-a", "wg.conf"));
        let fake = FakeAgent::spawn(UpBehavior::DelayedFirstUp(Duration::from_millis(300))).await;
        let manager = manager_with(&registry, data.path(), fake.clone());

        let first = {
            let manager = Arc::clone(&manager);
            tokio::spawn(async move { manager.start("office-a").await })
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
        let reply = manager
            .stop("office-a")
            .await
            .expect("stop во время старта");
        assert_eq!(
            reply,
            CliReply::Stopped {
                id: "office-a".into(),
                warning: None
            }
        );

        let reply = first.await.expect("join start1").expect("без паники");
        let CliReply::Error { message } = reply else {
            panic!("ожидали Error, получили {reply:?}");
        };
        assert_eq!(message, "бутылка остановлена во время запуска");

        // Up успел дойти и создать бутылку в аплаенсе — teardown отправил
        // Down за него (второй Down после Down самого stop); оба несут
        // поколение проигравшего старта.
        let ups = fake.journal.ups();
        assert_eq!(ups.len(), 1);
        assert_eq!(
            fake.journal.downs(),
            vec![
                ("office-a".to_string(), ups[0].instance),
                ("office-a".to_string(), ups[0].instance),
            ],
            "Down от stop и Down от teardown"
        );

        // Порты проигравшего старта освобождены; бутылки в карте нет.
        drop(
            std::net::TcpListener::bind(("127.0.0.1", ups[0].socks5_port))
                .expect("socks5-порт свободен"),
        );
        drop(
            std::net::TcpListener::bind(("127.0.0.1", ups[0].forwards[0].port))
                .expect("порт проброса свободен"),
        );
        assert!(manager.status().await.is_empty());
    }

    /// Host-старт без службы маршрутов — текст установки T7 (спека §2:
    /// без UAC-fallback). Проверка идёт раньше любых эффектов.
    #[tokio::test]
    async fn host_profile_start_without_svc_answers_installation_message() {
        let data = tempfile::tempdir().unwrap();
        let registry = registry_with(&host_profile("corp-vpn"));
        let fake = FakeAgent::spawn(UpBehavior::Ready).await;
        let manager = manager_with(&registry, data.path(), fake.clone());

        let reply = manager.start("corp-vpn").await.expect("ответ, не сбой");
        let CliReply::Error { message } = reply else {
            panic!("ожидали Error, получили {reply:?}");
        };
        assert_eq!(
            message,
            crate::svc_client::SVC_MISSING_MESSAGE,
            "текст установки службы T7"
        );
        assert!(
            fake.journal.ups().is_empty(),
            "к агенту host-профиль не доходит"
        );
        // Состояния нет: бутылка не поднималась (предусловие).
        assert!(manager.status().await.is_empty());
    }

    #[tokio::test]
    async fn missing_config_text_fails_the_bottle_with_clear_reason() {
        // 0.3: конфиг — текст в реестре; `None` (GUI прислал профиль без
        // конфига) — старт с понятной причиной, бутылка failed.
        let data = tempfile::tempdir().unwrap();
        let registry = crate::registry::Registry::new_shared();
        registry.write().expect("реестр").upsert(FullProfile {
            profile: env_profile("office-a", "wg.conf"),
            config_text: None,
            credentials: None,
        });
        let fake = FakeAgent::spawn(UpBehavior::Ready).await;
        let manager = manager_with(&registry, data.path(), fake.clone());

        let reply = manager.start("office-a").await.expect("ответ, не сбой");
        let CliReply::Error { message } = reply else {
            panic!("ожидали Error, получили {reply:?}");
        };
        assert!(
            message.contains("конфиг не задан"),
            "причина — отсутствие конфига: {message}"
        );
        assert!(message.contains("office-a"), "назван id бутылки: {message}");

        let bottles = manager.status().await;
        assert!(matches!(&bottles[0].state, BottleState::Failed { .. }));
        assert!(
            fake.journal.ups().is_empty(),
            "Up без конфига не отправляется"
        );
    }

    /// Удаление активной бутылки через GUI-диспетчер — отказ с подсказкой
    /// остановить; профиль остаётся в реестре.
    #[tokio::test]
    async fn gui_remove_of_active_bottle_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let registry = registry_with(&env_profile("office-a", "wg.conf"));
        let fake = FakeAgent::spawn(UpBehavior::Ready).await;
        let manager = manager_with(&registry, tmp.path(), fake);
        manager.start("office-a").await.expect("бутылка поднята");
        let daemon = crate::test_daemon(tmp.path(), "tok", Some(manager));
        daemon
            .registry
            .write()
            .expect("реестр")
            .upsert(full_profile_of(&env_profile("office-a", "wg.conf"), None));

        let reply = crate::session::gui_dispatch(
            &daemon,
            None,
            GuiRequest::RemoveProfile {
                id: "office-a".to_string(),
            },
        )
        .await;

        let GuiReply::Error { message } = reply else {
            panic!("ожидали Error, получили {reply:?}");
        };
        assert!(
            message.contains("остановите"),
            "подсказка остановки: {message}"
        );
        assert!(
            daemon
                .registry
                .read()
                .expect("реестр")
                .get("office-a")
                .is_some(),
            "профиль не тронут"
        );
    }

    /// Провалившаяся бутылка (Failed) удаляется без остановки:
    /// Failed-запись — не активная сессия (namespace разобран при
    /// неудаче старта), «остановите бутылку» для неё — дед-энд.
    #[tokio::test]
    async fn gui_remove_of_failed_bottle_succeeds() {
        let tmp = tempfile::tempdir().unwrap();
        let registry = registry_with(&env_profile("office-a", "wg.conf"));
        let fake = FakeAgent::spawn(UpBehavior::TunnelFailed(
            "туннель не поднялся: handshake timeout".to_string(),
        ))
        .await;
        let manager = manager_with(&registry, tmp.path(), fake);
        let reply = manager.start("office-a").await.expect("ответ, не сбой");
        assert!(matches!(reply, CliReply::Error { .. }), "start провалился");
        assert!(manager
            .status()
            .await
            .iter()
            .any(|state| matches!(state.state, BottleState::Failed { .. })));
        let daemon = crate::test_daemon(tmp.path(), "tok", Some(manager));
        daemon
            .registry
            .write()
            .expect("реестр")
            .upsert(full_profile_of(&env_profile("office-a", "wg.conf"), None));

        let reply = crate::session::gui_dispatch(
            &daemon,
            None,
            GuiRequest::RemoveProfile {
                id: "office-a".to_string(),
            },
        )
        .await;

        assert_eq!(reply, GuiReply::Ok, "Failed-бутылка удаляема без stop");
        assert!(daemon
            .registry
            .read()
            .expect("реестр")
            .get("office-a")
            .is_none());
    }

    /// Upgrade при живой бутылке — отказ (Review Focus M3 #2): сносить
    /// дистрибуцию под работающими бутылками нельзя.
    #[tokio::test]
    async fn dispatch_upgrade_with_live_bottle_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let registry = registry_with(&env_profile("office-a", "wg.conf"));
        let fake = FakeAgent::spawn(UpBehavior::Ready).await;
        let manager = manager_with(&registry, tmp.path(), fake);
        manager.start("office-a").await.expect("бутылка поднята");
        let daemon = crate::test_daemon(tmp.path(), "tok", Some(manager));
        daemon
            .registry
            .write()
            .expect("реестр")
            .upsert(full_profile_of(&env_profile("office-a", "wg.conf"), None));

        let reply = crate::pipe::dispatch(
            &daemon,
            None,
            bottle_core::ipc::CliRequest::Upgrade { force: false },
        )
        .await;

        let CliReply::Error { message } = reply else {
            panic!("ожидали Error, получили {reply:?}");
        };
        assert!(
            message.contains("остановите"),
            "требование остановить бутылки: {message}"
        );
    }

    /// Повторный stop уже остановленной — no-op с предупреждением,
    /// не ошибка (спека §5.2).
    #[tokio::test]
    async fn stop_of_stopped_bottle_is_noop_with_warning() {
        let tmp = tempfile::tempdir().unwrap();
        let registry = registry_with(&env_profile("office-a", "wg.conf"));
        let fake = FakeAgent::spawn(UpBehavior::Ready).await;
        let manager = manager_with(&registry, tmp.path(), fake);
        manager.start("office-a").await.expect("бутылка поднята");
        let first = manager.stop("office-a").await.expect("первый stop");
        assert_eq!(
            first,
            CliReply::Stopped {
                id: "office-a".into(),
                warning: None
            }
        );

        let reply = manager.stop("office-a").await.expect("второй stop");

        assert_eq!(
            reply,
            CliReply::Stopped {
                id: "office-a".into(),
                warning: Some("не была запущена".to_string())
            }
        );
    }

    #[tokio::test]
    async fn gui_dispatch_wires_start_and_stop_to_manager() {
        let tmp = tempfile::tempdir().unwrap();
        let registry = registry_with(&env_profile("office-a", "wg.conf"));
        let fake = FakeAgent::spawn(UpBehavior::Ready).await;
        let manager = manager_with(&registry, tmp.path(), fake);
        let daemon = crate::test_daemon(tmp.path(), "tok", Some(manager));

        // Start через GUI-диспетчер.
        let reply = crate::session::gui_dispatch(
            &daemon,
            None,
            GuiRequest::StartBottle {
                id: "office-a".to_string(),
            },
        )
        .await;
        assert_eq!(reply, GuiReply::Ok);

        // Менеджер видит поднятую бутылку.
        let status = daemon.manager.as_ref().expect("менеджер").status().await;
        assert_eq!(status.len(), 1);
        assert_eq!(status[0].id, "office-a");
        assert!(matches!(status[0].state, BottleState::Up));

        // Stop и очистка статуса.
        let reply = crate::session::gui_dispatch(
            &daemon,
            None,
            GuiRequest::StopBottle {
                id: "office-a".to_string(),
            },
        )
        .await;
        assert_eq!(reply, GuiReply::Ok);
        assert!(daemon
            .manager
            .as_ref()
            .expect("менеджер")
            .status()
            .await
            .is_empty());
    }

    /// Новая подписка сразу получает уже существующий рантайм и OTP: GUI не
    /// обязано быть подключённым в момент перехода бутылки или появления challenge.
    #[tokio::test]
    async fn subscribe_sends_existing_runtime_and_otp_snapshot() {
        let tmp = tempfile::tempdir().unwrap();
        let registry = registry_with(&env_profile("office-a", "wg.conf"));
        let fake = FakeAgent::spawn(UpBehavior::Ready).await;
        let manager = Arc::new(BottleManager::new(
            registry,
            tmp.path().to_path_buf(),
            Arc::new(fake),
        ));
        manager.runtime.lock().await.insert(
            "office-a".to_string(),
            Runtime {
                state: BottleState::Up,
                generation: 1,
                health_degraded: false,
                listeners: None,
                tasks: JoinSet::new(),
            },
        );
        let (otp_tx, _otp_rx) = tokio::sync::oneshot::channel();
        manager.pending_otp.lock().await.insert(
            ("office-a".to_string(), 41),
            PendingOtp {
                prompt: "Введите код".to_string(),
                response: Some(otp_tx),
            },
        );
        let daemon = crate::test_daemon(tmp.path(), "tok", Some(manager));
        let shutdown = tokio_util::sync::CancellationToken::new();
        let (client, server) = tokio::io::duplex(8192);
        let task = tokio::spawn(crate::session::handle_connection(
            server,
            daemon,
            shutdown.clone(),
        ));
        let (read_half, mut write_half) = tokio::io::split(client);
        let mut buf = BytesMut::new();
        LengthJsonCodec::<serde_json::Value>::new()
            .encode(
                serde_json::to_value(GuiRequest::Subscribe {
                    token: "tok".to_string(),
                })
                .unwrap(),
                &mut buf,
            )
            .unwrap();
        write_half.write_all(&buf).await.unwrap();
        let mut reader = FramedRead::new(read_half, LengthJsonCodec::<serde_json::Value>::new());
        let ack = tokio::time::timeout(Duration::from_secs(2), reader.next())
            .await
            .expect("ACK в пределах тайм-аута")
            .expect("ACK кадр")
            .expect("ACK разбирается");
        assert_eq!(
            serde_json::from_value::<GuiReply>(ack).unwrap(),
            GuiReply::Ok
        );
        let snapshot = tokio::time::timeout(Duration::from_secs(2), reader.next())
            .await
            .expect("снимок в пределах тайм-аута")
            .expect("кадр снимка")
            .expect("снимок разбирается");
        let event: bottle_core::ipc::DaemonEvent = serde_json::from_value(snapshot).unwrap();
        assert!(
            matches!(
                event,
                bottle_core::ipc::DaemonEvent::StateChanged { ref id, ref state, .. }
                    if id == "office-a" && state == "up"
            ),
            "начальный снимок: {event:?}"
        );
        let otp_frame = tokio::time::timeout(Duration::from_secs(2), reader.next())
            .await
            .expect("OTP-снимок в пределах тайм-аута")
            .expect("кадр OTP-снимка")
            .expect("OTP-снимок разбирается");
        let otp_event: bottle_core::ipc::DaemonEvent = serde_json::from_value(otp_frame).unwrap();
        assert!(
            matches!(
                otp_event,
                bottle_core::ipc::DaemonEvent::OtpRequested {
                    ref id,
                    request_id: 41,
                    ref prompt,
                } if id == "office-a" && prompt == "Введите код"
            ),
            "ожидающий challenge воспроизведён: {otp_event:?}"
        );
        shutdown.cancel();
        task.await.unwrap();
    }

    /// Событийный журнал (спека §6): успешный start шлёт bottle.up
    /// подписчикам шины (id + реальный порт) и пишет строку в файл;
    /// провал старта — bottle.failed с причиной.
    #[tokio::test]
    async fn start_and_failure_emit_events_to_bus_and_file() {
        let tmp = tempfile::tempdir().unwrap();
        let registry = registry_with(&env_profile("office-a", "wg.conf"));
        let fake = FakeAgent::spawn(UpBehavior::Ready).await;
        let (events, mut rx) = tokio::sync::broadcast::channel(8);
        let log: crate::logging::SharedEventLog = std::sync::Arc::new(std::sync::Mutex::new(Some(
            crate::logging::EventLog::open(tmp.path()).unwrap(),
        )));
        let manager =
            BottleManager::new(registry.clone(), tmp.path().to_path_buf(), Arc::new(fake))
                .with_event_sink(events.clone(), log.clone());

        manager.start("office-a").await.expect("бутылка поднята");

        let pushed = rx.try_recv().expect("событие starting");
        assert!(
            matches!(
                pushed,
                bottle_core::ipc::DaemonEvent::StateChanged { ref id, ref state, .. }
                    if id == "office-a" && state == "starting"
            ),
            "starting: {pushed:?}"
        );
        let pushed = rx.try_recv().expect("событие up");
        assert!(
            matches!(
                pushed,
                bottle_core::ipc::DaemonEvent::StateChanged { ref id, ref state, socks5: Some(_), .. }
                    if id == "office-a" && state == "up"
            ),
            "up: {pushed:?}"
        );
        let pushed = rx.try_recv().expect("событие bottle.up");
        let bottle_core::ipc::DaemonEvent::Log(event) = pushed else {
            panic!("ожидали Log, получили {pushed:?}");
        };
        assert_eq!(event.event, "bottle.up");
        assert_eq!(event.ctx["id"], "office-a");
        let port = event.ctx["port"].as_u64().unwrap_or(0);
        assert!(port > 0, "реальный порт слушателя: {port}");
        let content = std::fs::read_to_string(tmp.path().join("events.jsonl")).unwrap();
        assert!(content.contains(r#""event":"bottle.up""#), "строка в файле");

        // Провал старта — bottle.failed с причиной.
        registry
            .write()
            .expect("реестр")
            .upsert(full_profile_of(&env_profile("office-b", "wg.conf"), None));
        let failing = BottleManager::new(
            registry,
            tmp.path().join("m2"),
            Arc::new(
                FakeAgent::spawn(UpBehavior::TunnelFailed("туннель не поднялся".to_string())).await,
            ),
        )
        .with_event_sink(events, log);
        let reply = failing.start("office-b").await.expect("ответ, не сбой");
        assert!(matches!(reply, CliReply::Error { .. }), "start провалился");

        let pushed = rx.try_recv().expect("событие starting при ошибке");
        assert!(
            matches!(
                pushed,
                bottle_core::ipc::DaemonEvent::StateChanged { ref id, ref state, .. }
                    if id == "office-b" && state == "starting"
            ),
            "starting: {pushed:?}"
        );
        let pushed = rx.try_recv().expect("событие failed");
        assert!(
            matches!(
                pushed,
                bottle_core::ipc::DaemonEvent::StateChanged { ref id, ref state, detail: Some(_), .. }
                    if id == "office-b" && state == "failed"
            ),
            "failed: {pushed:?}"
        );
        let pushed = rx.try_recv().expect("событие bottle.failed");
        let bottle_core::ipc::DaemonEvent::Log(event) = pushed else {
            panic!("ожидали Log, получили {pushed:?}");
        };
        assert_eq!(event.event, "bottle.failed");
        assert_eq!(event.ctx["id"], "office-b");
        assert!(
            event.desc.contains("туннель не поднялся"),
            "причина в описании: {}",
            event.desc
        );
    }

    // ------------------------------------------------------------------
    // Живучесть T11 (спека §9): персистентные поколения, health-цикл,
    // смерти relay-задач.
    // ------------------------------------------------------------------

    /// Seed очередного запуска: без файла — текущее время; при коллизии
    /// содержимого (тот же ms, часы ушли назад) — увеличение.
    #[test]
    fn next_seed_advances_on_collision() {
        const NOW: u64 = 1_700_000_000_123;
        assert_eq!(next_seed(None, NOW), NOW, "первое создание — now");
        assert_eq!(
            next_seed(Some(NOW), NOW),
            NOW + 1,
            "коллизия содержимого — увеличить"
        );
        assert_eq!(
            next_seed(Some(NOW + 7), NOW),
            NOW + 8,
            "часы ушли назад — увеличить за файлом"
        );
        assert_eq!(
            next_seed(Some(NOW - 5), NOW),
            NOW,
            "время ушло вперёд — просто now"
        );
    }

    /// (д) generation-seed: файл создаётся при первом менеджере, повторный
    /// «запуск демона» над тем же каталогом читает/продвигает его;
    /// instance-диапазоны двух запусков не пересекаются (разные seed).
    #[tokio::test]
    async fn generation_seed_persists_and_boot_instances_are_disjoint() {
        let data = tempfile::tempdir().unwrap();
        let registry = registry_with(&env_profile("office-a", "wg.conf"));

        // Первый запуск: файл создан, instance = seed << 20 | 0.
        let fake1 = FakeAgent::spawn(UpBehavior::Ready).await;
        let boot1 = manager_with(&registry, data.path(), fake1.clone());
        boot1.start("office-a").await.expect("start boot1");
        let seed1 = read_generation_seed(data.path());
        let instance1 = fake1.journal.ups()[0].instance;
        assert_eq!(instance1, seed1 << 20, "младшие 20 бит — счётчик с нуля");
        drop(boot1);

        // Второй запуск над тем же каталогом: seed прочитан и продвинут
        // (даже если оба менеджера созданы в одну миллисекунду).
        let fake2 = FakeAgent::spawn(UpBehavior::Ready).await;
        let boot2 = manager_with(&registry, data.path(), fake2.clone());
        let seed2 = read_generation_seed(data.path());
        assert!(
            seed2 > seed1,
            "seed второго запуска больше: {seed2} vs {seed1}"
        );
        boot2.start("office-a").await.expect("start boot2");
        let instance2 = fake2.journal.ups()[0].instance;
        assert_eq!(instance2, seed2 << 20);
        assert_ne!(
            instance1 >> 20,
            instance2 >> 20,
            "instance-диапазоны запусков не пересекаются"
        );
        assert!(instance2 > instance1);

        // Файл на месте и содержит десятичное u64 (формат переживает
        // перезапуск демона).
        let text = std::fs::read_to_string(data.path().join("generation-seed")).unwrap();
        assert_eq!(text.trim().parse::<u64>().unwrap(), seed2);
    }

    /// instance монотонно растёт в пределах запуска (каждый start — новый
    /// номер, общий префикс seed).
    #[tokio::test]
    async fn instances_rise_monotonically_within_boot() {
        let data = tempfile::tempdir().unwrap();
        let registry = registry_with(&env_profile("office-a", "wg.conf"));
        let fake = FakeAgent::spawn(UpBehavior::Ready).await;
        let manager = manager_with(&registry, data.path(), fake.clone());

        manager.start("office-a").await.expect("start 1");
        manager.stop("office-a").await.expect("stop 1");
        manager.start("office-a").await.expect("start 2");
        manager.stop("office-a").await.expect("stop 2");
        manager.start("office-a").await.expect("start 3");

        let instances: Vec<u64> = fake.journal.ups().iter().map(|up| up.instance).collect();
        assert_eq!(instances.len(), 3);
        assert!(instances[0] < instances[1] && instances[1] < instances[2]);
        let seed = read_generation_seed(data.path());
        for instance in instances {
            assert_eq!(instance >> 20, seed, "префикс запуска общий");
        }
    }

    /// Пины продакшн-таймингов живучести: период 10 с, бэкофф 5/15/60/60…
    #[test]
    fn health_period_and_backoff_pins() {
        assert_eq!(HEALTH_CHECK_PERIOD, Duration::from_secs(10));
        let timing = ResilienceTiming::default();
        assert_eq!(timing.backoff(0), Duration::from_secs(5));
        assert_eq!(timing.backoff(1), Duration::from_secs(15));
        assert_eq!(timing.backoff(2), Duration::from_secs(60));
        assert_eq!(
            timing.backoff(700),
            Duration::from_secs(60),
            "дальше — 60 с"
        );
        assert_eq!(timing.tunnel_backoff(0), Duration::from_secs(15));
        assert_eq!(timing.tunnel_backoff(1), Duration::from_secs(30));
        assert_eq!(timing.tunnel_backoff(2), Duration::from_secs(60));
        assert_eq!(timing.tunnel_backoff(700), Duration::from_secs(60));
    }

    /// (а-env, б) Таймлайн живучести: агент умер → env-бутылка `Degraded`
    /// (метка агента, порты за бутылкой); агент воскрес → бутылка снова
    /// `up`: повторный Up с ДРУГИМ instance-поколением, Down старого
    /// поколения гасил призрака, свежий socks5-порт слушает и negotiate
    /// проходит, старые слушатели закрыты.
    #[tokio::test]
    async fn agent_death_degrades_env_bottle_and_recovery_restores_it() {
        let data = tempfile::tempdir().unwrap();
        let registry = registry_with(&env_profile("office-a", "wg.conf"));
        let fake = FakeAgent::spawn(UpBehavior::Ready).await;
        let no_backoff = ResilienceTiming {
            reconnect_backoff: vec![Duration::from_millis(0)],
            tunnel_restart_backoff: vec![Duration::from_millis(0)],
        };
        let manager = manager_with_timing(&registry, data.path(), fake.clone(), no_backoff);
        let shutdown = tokio_util::sync::CancellationToken::new();
        manager.spawn_health_loop(shutdown.clone(), Duration::from_millis(25));

        manager.start("office-a").await.expect("start");
        let first = wait_state(&manager, "office-a", is_up, "первичный подъём").await;
        let socks5_first = first.socks5.expect("порт назначен");
        let instance_first = fake.journal.ups()[0].instance;

        // Агент умер (wsl --shutdown): ≤ пары периодов — Degraded.
        fake.kill();
        let degraded = wait_state(
            &manager,
            "office-a",
            is_degraded_by_agent,
            "деградация после смерти агента",
        )
        .await;
        assert!(degraded.socks5.is_some(), "порты остаются за бутылкой");

        // Агент воскрес (рестарт VM с чистым реестром): бутылка снова up.
        fake.resurrect();
        let restored = wait_state(&manager, "office-a", is_up, "восстановление").await;

        // Повторный Up — новое instance-поколение того же запуска
        // (старшие биты — seed, младшие — следующий счётчик).
        let ups = fake.journal.ups();
        assert_eq!(ups.len(), 2, "ровно один повторный Up: {:?}", ups);
        assert_ne!(
            ups[1].instance, instance_first,
            "поколение восстановления новое"
        );
        assert_eq!(
            ups[1].instance >> 20,
            instance_first >> 20,
            "тот же запуск демона — тот же seed"
        );
        // Призрак убран: перед повторным Up уходил Down старого поколения.
        assert!(
            fake.journal
                .downs()
                .contains(&("office-a".to_string(), instance_first)),
            "Down старого поколения: {:?}",
            fake.journal.downs()
        );

        // Новый socks5-порт слушает и обслуживает negotiate (новые порты
        // допустимы — ассерт «какой-то порт слушает и negotiate проходит»).
        let socks5_restored = restored.socks5.expect("порт восстановления");
        let mut sock = TcpStream::connect(("127.0.0.1", socks5_restored))
            .await
            .expect("подключение к восстановленному socks5");
        sock.write_all(b"\x05\x01\x00").await.expect("greeting");
        let mut method = [0u8; 2];
        tokio::time::timeout(Duration::from_secs(5), sock.read_exact(&mut method))
            .await
            .expect("SOCKS-handshake не должен зависать")
            .expect("выбор метода");
        assert_eq!(&method, b"\x05\x00", "воскресший релей ответил no-auth");

        // Старые слушатели закрыты (если порт не переиспользован).
        if socks5_restored != socks5_first {
            assert!(
                TcpStream::connect(("127.0.0.1", socks5_first))
                    .await
                    .is_err(),
                "старый порт закрыт после восстановления"
            );
        }

        // Цикл стабилен: агент жив, лишних Up нет.
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(
            fake.journal.ups().len(),
            2,
            "повторных Up при живом агенте нет"
        );
        shutdown.cancel();
    }

    /// Краткий сбой только control-канала не является смертью VPN. После
    /// возвращения агента его `Status = up` — источник истины: демон принимает
    /// живой туннель, а не превращает ответ ALREADY_UP на лишний повторный
    /// запуск в ложный Failed. Порты и relay-задачи остаются прежними.
    #[tokio::test]
    async fn agent_control_recovery_adopts_live_tunnel_without_restart() {
        let data = tempfile::tempdir().unwrap();
        let registry = registry_with(&env_profile("office-a", "wg.conf"));
        let fake = FakeAgent::spawn(UpBehavior::Ready).await;
        let manager = manager_with_timing(
            &registry,
            data.path(),
            fake.clone(),
            ResilienceTiming {
                reconnect_backoff: vec![Duration::ZERO],
                tunnel_restart_backoff: vec![Duration::ZERO],
            },
        );
        manager.start("office-a").await.expect("поднята");
        let first = runtime_of(&manager, "office-a").await;

        fake.suspend_control();
        manager.health_pass().await;
        let degraded = runtime_of(&manager, "office-a").await;
        assert!(is_degraded_by_agent(&degraded.state));
        assert_eq!(degraded.socks5, first.socks5);

        fake.resurrect();
        manager.health_pass().await;

        let restored = runtime_of(&manager, "office-a").await;
        assert!(is_up(&restored.state), "{:?}", restored.state);
        assert_eq!(restored.socks5, first.socks5, "SOCKS5-порт сохранён");
        assert_eq!(restored.forwards, first.forwards, "пробросы сохранены");
        assert_eq!(fake.journal.ups().len(), 1, "повторного Up не было");
        assert!(fake.journal.downs().is_empty(), "живой туннель не гасили");
        assert!(!manager
            .health
            .lock()
            .await
            .tunnel_recoveries
            .contains_key("office-a"));

        let mut sock = TcpStream::connect(("127.0.0.1", restored.socks5.unwrap()))
            .await
            .expect("прежний SOCKS5-слушатель продолжает принимать соединения");
        sock.write_all(b"\x05\x01\x00").await.expect("greeting");
        let mut method = [0u8; 2];
        tokio::time::timeout(Duration::from_secs(5), sock.read_exact(&mut method))
            .await
            .expect("прежний relay не должен зависать")
            .expect("выбор метода");
        assert_eq!(&method, b"\x05\x00");
    }

    /// Деградация не трогает host-часть и не требует бэкоффа при живом
    /// агенте: бутылка остаётся up, Up не дублируются.
    #[tokio::test]
    async fn health_pass_with_alive_agent_keeps_bottle_up() {
        let data = tempfile::tempdir().unwrap();
        let registry = registry_with(&env_profile("office-a", "wg.conf"));
        let fake = FakeAgent::spawn(UpBehavior::Ready).await;
        let manager = manager_with(&registry, data.path(), fake.clone());

        manager.start("office-a").await.expect("start");
        for _ in 0..3 {
            manager.health_pass().await;
        }
        assert!(matches!(
            runtime_of(&manager, "office-a").await.state,
            BottleState::Up
        ));
        assert_eq!(fake.journal.ups().len(), 1, "лишних Up нет");
    }

    /// (в-env) Смерть relay-задачи (не по остановке): бутылка получает
    /// `Degraded{причина}` — не `failed`, слушатели живут.
    /// Окно восстановления vs пользовательский stop (рулинг
    /// M3-бэклога): health уже снял бутылку (свой stop), start ещё не
    /// начался. Пользовательский stop в этом окне — команда «не
    /// поднимай обратно»: восстановление обязано пропустить start.
    ///
    /// Хореография: гейт Down задерживает ответ агенту → restore паркует
    /// в send_down ПОСЛЕ вынимания записи из runtime → no-op stop
    /// пользователя попадает точно между stop и start восстановления.
    #[tokio::test]
    async fn user_stop_during_recovery_window_prevents_repost() {
        let data = tempfile::tempdir().unwrap();
        let registry = registry_with(&env_profile("office-a", "wg.conf"));
        let fake = FakeAgent::spawn(UpBehavior::Ready).await;
        let manager = manager_with(&registry, data.path(), fake.clone());
        manager.start("office-a").await.expect("поднята");

        // Смерть агента → деградация; воскрешение с зажатым Down-гейтом.
        fake.kill();
        manager.health_pass().await;
        let gate = fake.journal.down_gate.clone();
        let _held = gate.lock().await;
        fake.resurrect();

        // Восстановление в фоне: паркуется в Down (гейт).
        let restoring = tokio::spawn({
            let manager = manager.clone();
            async move { manager.restore_after_recovery().await }
        });
        // Ждём вынимания бутылки из runtime (stop восстановления
        // начался; entry ушёл из карты до send_down).
        let mut removed = false;
        for _ in 0..500 {
            if manager.status().await.is_empty() {
                removed = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(removed, "восстановление начало свой stop");

        // Пользовательский stop в окне — no-op с предупреждением.
        let reply = manager.stop("office-a").await.expect("ответ, не сбой");
        assert_eq!(
            reply,
            CliReply::Stopped {
                id: "office-a".into(),
                warning: Some("не была запущена".to_string())
            }
        );

        // Отпускаем Down: восстановление обязано увидеть флаг и НЕ
        // поднимать бутылку обратно.
        drop(_held);
        restoring.await.expect("restore завершился");

        assert!(
            manager.status().await.is_empty(),
            "бутылка не поднята обратно против воли пользователя"
        );
        assert_eq!(
            fake.journal.ups().len(),
            1,
            "второго Up не было: {:?}",
            fake.journal.ups().len()
        );
    }

    /// Пин T11-концерна (M3-бэклог): без активных env-бутылок
    /// health-проход не будит WSL — alive-пробы не уходят; с живой
    /// бутылкой агент опрашивается.
    #[tokio::test]
    async fn dead_tunnel_recovers_without_marking_agent_down() {
        let data = tempfile::tempdir().unwrap();
        let registry = registry_with(&env_profile("office-a", "wg.conf"));
        let fake = FakeAgent::spawn(UpBehavior::Ready).await;
        let manager = manager_with(&registry, data.path(), fake.clone());
        manager.start("office-a").await.expect("поднята");
        fake.journal.kill_tunnel("office-a");

        manager.health_pass().await;
        assert_eq!(
            fake.journal.ups().len(),
            1,
            "первая проба только подозрение"
        );
        manager.health_pass().await;

        assert!(is_up(&runtime_of(&manager, "office-a").await.state));
        assert!(manager.health.lock().await.agent_up);
        assert_eq!(fake.journal.ups().len(), 2, "один восстановительный Up");
    }

    #[tokio::test]
    async fn single_failed_tunnel_probe_does_not_restart_bottle() {
        let data = tempfile::tempdir().unwrap();
        let registry = registry_with(&env_profile("office-a", "wg.conf"));
        let fake = FakeAgent::spawn(UpBehavior::Ready).await;
        let manager = manager_with(&registry, data.path(), fake.clone());
        manager.start("office-a").await.expect("поднята");
        fake.journal.kill_tunnel("office-a");

        manager.health_pass().await;
        fake.journal.dead_tunnels.lock().unwrap().remove("office-a");
        manager.health_pass().await;

        assert!(matches!(
            runtime_of(&manager, "office-a").await.state,
            BottleState::Up
        ));
        assert_eq!(
            fake.journal.ups().len(),
            1,
            "одиночный down, за которым следует up, не запускает восстановление"
        );
    }

    #[tokio::test]
    async fn dead_otp_tunnel_waits_for_manual_start_without_second_up() {
        let data = tempfile::tempdir().unwrap();
        let mut profile = env_profile("office-a", "wg.conf");
        if let VpnConfig::Env { otp, .. } = &mut profile.vpn {
            *otp = true;
        }
        let registry = registry_with(&profile);
        let fake = FakeAgent::spawn(UpBehavior::Ready).await;
        let manager = manager_with(&registry, data.path(), fake.clone());
        manager.start("office-a").await.expect("поднята");
        fake.journal.kill_tunnel("office-a");

        manager.health_pass().await;
        manager.health_pass().await;

        let state = runtime_of(&manager, "office-a").await.state;
        assert!(
            matches!(state, BottleState::Failed { ref reason } if reason.contains("Старт")),
            "нужен явный ручной запуск: {state:?}"
        );
        assert_eq!(fake.journal.ups().len(), 1, "повторного Up с OTP нет");
        assert!(manager.pending_otp.lock().await.is_empty());
    }

    #[tokio::test]
    async fn agent_recovery_does_not_restart_otp_bottle() {
        let data = tempfile::tempdir().unwrap();
        let mut profile = env_profile("office-a", "wg.conf");
        if let VpnConfig::Env { otp, .. } = &mut profile.vpn {
            *otp = true;
        }
        let registry = registry_with(&profile);
        let fake = FakeAgent::spawn(UpBehavior::Ready).await;
        let manager = manager_with_timing(
            &registry,
            data.path(),
            fake.clone(),
            ResilienceTiming {
                reconnect_backoff: vec![Duration::ZERO],
                tunnel_restart_backoff: vec![Duration::ZERO],
            },
        );
        manager.start("office-a").await.expect("поднята");
        fake.kill();
        manager.health_pass().await;
        fake.resurrect();

        manager.health_pass().await;

        assert!(matches!(
            runtime_of(&manager, "office-a").await.state,
            BottleState::Failed { .. }
        ));
        assert_eq!(fake.journal.ups().len(), 1, "после recovery нет нового Up");
        assert!(manager.pending_otp.lock().await.is_empty());
    }

    #[tokio::test]
    async fn health_pass_skips_agent_probe_without_active_env_bottles() {
        let data = tempfile::tempdir().unwrap();
        let registry = registry_with(&env_profile("office-a", "wg.conf"));
        let fake = FakeAgent::spawn(UpBehavior::Ready).await;
        let manager = manager_with(&registry, data.path(), fake.clone());

        // Ни одной бутылки: три прохода — ноль проб агента.
        for _ in 0..3 {
            manager.health_pass().await;
        }
        assert_eq!(
            fake.journal.probes(),
            0,
            "восстанавливать некого — VM пусть спит (никаких wsl.exe-проб)"
        );

        // Живая бутылка: проба обязательна.
        manager.start("office-a").await.expect("поднята");
        fake.journal.reset_probes();
        manager.health_pass().await;
        assert!(
            fake.journal.probes() >= 1,
            "живая бутылка — агент опрашивается"
        );
    }

    #[tokio::test]
    async fn repeated_tunnel_death_waits_for_bottle_backoff_before_third_up() {
        let data = tempfile::tempdir().unwrap();
        let registry = registry_with(&env_profile("office-a", "wg.conf"));
        let fake = FakeAgent::spawn(UpBehavior::Ready).await;
        let manager = manager_with_timing(
            &registry,
            data.path(),
            fake.clone(),
            ResilienceTiming {
                reconnect_backoff: vec![Duration::ZERO],
                tunnel_restart_backoff: vec![Duration::from_secs(60)],
            },
        );
        manager.start("office-a").await.expect("поднята");

        fake.journal.kill_tunnel("office-a");
        manager.health_pass().await;
        manager.health_pass().await;
        assert_eq!(fake.journal.ups().len(), 2, "первый restart немедленный");

        fake.journal.kill_tunnel("office-a");
        manager.health_pass().await;
        manager.health_pass().await;
        assert_eq!(
            fake.journal.ups().len(),
            2,
            "повторный постоянный сбой не запускает третий Up сразу"
        );
        assert!(matches!(
            runtime_of(&manager, "office-a").await.state,
            BottleState::Degraded { .. }
        ));

        manager
            .health
            .lock()
            .await
            .tunnel_recoveries
            .get_mut("office-a")
            .expect("расписание бутылки")
            .next_attempt = Some(tokio::time::Instant::now());
        manager.health_pass().await;

        assert!(is_up(&runtime_of(&manager, "office-a").await.state));
        assert_eq!(
            fake.journal.ups().len(),
            3,
            "после истечения backoff выполняется ровно один отложенный Up"
        );
    }

    #[tokio::test]
    async fn health_pass_does_not_probe_appliance_while_bottle_is_starting() {
        let data = tempfile::tempdir().unwrap();
        let registry = registry_with(&env_profile("office-a", "wg.conf"));
        let fake = FakeAgent::spawn(UpBehavior::Ready).await;
        let manager = manager_with(&registry, data.path(), fake.clone());
        manager.runtime.lock().await.insert(
            "office-a".to_string(),
            Runtime {
                state: BottleState::Starting,
                generation: 1,
                health_degraded: false,
                listeners: None,
                tasks: JoinSet::new(),
            },
        );

        manager.health_pass().await;

        assert_eq!(
            fake.journal.probes(),
            0,
            "ожидание Up не должно превращаться в ложную смерть appliance"
        );
        assert!(matches!(
            runtime_of(&manager, "office-a").await.state,
            BottleState::Starting
        ));
    }

    #[tokio::test]
    async fn shutdown_waits_for_inflight_start_and_blocks_recovery_and_new_starts() {
        let data = tempfile::tempdir().unwrap();
        let registry = registry_with(&env_profile("office-a", "wg.conf"));
        let fake = FakeAgent::spawn(UpBehavior::DelayedFirstUp(Duration::from_millis(80))).await;
        let manager = manager_with(&registry, data.path(), fake.clone());

        let starting = tokio::spawn({
            let manager = Arc::clone(&manager);
            async move { manager.start("office-a").await }
        });
        for _ in 0..100 {
            if !fake.journal.ups().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        assert_eq!(fake.journal.ups().len(), 1, "отложенный Up начался");

        let stopping = tokio::spawn({
            let manager = Arc::clone(&manager);
            async move { manager.shutdown().await }
        });
        tokio::time::sleep(Duration::from_millis(15)).await;
        assert!(!starting.is_finished(), "Up всё ещё выполняется");
        assert!(
            !stopping.is_finished(),
            "shutdown обязан ждать in-flight start, а не снять пустой runtime"
        );

        assert!(matches!(
            starting.await.unwrap().unwrap(),
            CliReply::Started { .. }
        ));
        assert!(stopping.await.unwrap().is_empty());
        assert_eq!(
            fake.journal.downs().len(),
            1,
            "завершённый Up затем остановлен"
        );

        manager.health_pass().await;
        let rejected = manager.start("office-a").await.unwrap();
        assert!(
            matches!(rejected, CliReply::Error { message } if message.contains("демон останавливается"))
        );
        assert_eq!(fake.journal.ups().len(), 1, "после shutdown новых Up нет");
        assert!(manager.shutdown().await.is_empty());
        assert_eq!(
            fake.journal.downs().len(),
            1,
            "повторный shutdown не отправляет лишний Down"
        );
    }

    #[tokio::test]
    async fn shutdown_terminates_appliance_when_down_is_unconfirmed() {
        let data = tempfile::tempdir().unwrap();
        let registry = registry_with(&env_profile("office-a", "wg.conf"));
        let fake = FakeAgent::spawn(UpBehavior::Ready).await;
        let manager = manager_with(&registry, data.path(), fake.clone());
        manager.start("office-a").await.expect("бутылка поднята");
        fake.kill();

        let failed = manager.shutdown().await;

        assert!(failed.is_empty(), "принудительный terminate подтверждён");
        assert_eq!(
            fake.journal.terminations.lock().unwrap().as_slice(),
            [TunnelProtocol::WireGuard]
        );
        assert!(
            manager.status().await.iter().all(|b| b.id != "office-a"),
            "остановленная бутылка отсутствует в активном runtime"
        );
    }

    #[derive(Default)]
    struct ProbeConnector {
        main_up: std::sync::atomic::AtomicBool,
        ngate_up: std::sync::atomic::AtomicBool,
        protocols: Mutex<Vec<TunnelProtocol>>,
        status_protocols: Mutex<Vec<TunnelProtocol>>,
    }

    #[async_trait]
    impl AgentConnect for ProbeConnector {
        async fn connect(&self) -> Result<ApplianceHandle, DaemonError> {
            Err(DaemonError::Appliance(
                "connect не используется в health-тесте".to_string(),
            ))
        }

        async fn alive(&self) -> bool {
            self.main_up.load(std::sync::atomic::Ordering::SeqCst)
        }

        async fn alive_for(&self, protocol: TunnelProtocol) -> bool {
            self.protocols.lock().unwrap().push(protocol);
            let up = if protocol == TunnelProtocol::Ngate {
                &self.ngate_up
            } else {
                &self.main_up
            };
            up.load(std::sync::atomic::Ordering::SeqCst)
        }

        async fn tunnel_states_for(
            &self,
            protocol: TunnelProtocol,
        ) -> Result<Vec<BottleStatusInfo>, DaemonError> {
            self.status_protocols.lock().unwrap().push(protocol);
            if !self.alive_for(protocol).await {
                return Err(DaemonError::Appliance(format!(
                    "апплайенс {protocol:?} недоступен в health-тесте"
                )));
            }
            Ok(vec![BottleStatusInfo {
                id: if protocol == TunnelProtocol::Ngate {
                    "office-ngate"
                } else {
                    "office-a"
                }
                .to_string(),
                state: "up".to_string(),
                detail: None,
            }])
        }
    }

    #[tokio::test]
    async fn health_checks_each_active_appliance() {
        let data = tempfile::tempdir().unwrap();
        let registry = registry_with(&env_profile("office-a", "wg.conf"));
        let mut ngate = env_profile("office-ngate", "console_client.ini");
        ngate.vpn = VpnConfig::Env {
            protocol: TunnelProtocol::Ngate,
            config: "console_client.ini".to_string(),
            otp: false,
        };
        registry
            .write()
            .unwrap()
            .upsert(full_profile_of(&ngate, None));
        let connector = Arc::new(ProbeConnector::default());
        connector
            .main_up
            .store(true, std::sync::atomic::Ordering::SeqCst);
        connector
            .ngate_up
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let manager = BottleManager::new(registry, data.path().to_path_buf(), connector.clone());
        for id in ["office-a", "office-ngate"] {
            manager.runtime.lock().await.insert(
                id.to_string(),
                Runtime {
                    state: BottleState::Up,
                    generation: 1,
                    health_degraded: false,
                    listeners: None,
                    tasks: JoinSet::new(),
                },
            );
        }

        assert!(manager.probe_active_appliances().await.all_alive());
        assert_eq!(
            connector.protocols.lock().unwrap().as_slice(),
            [TunnelProtocol::WireGuard, TunnelProtocol::Ngate]
        );

        connector
            .ngate_up
            .store(false, std::sync::atomic::Ordering::SeqCst);
        assert!(!manager.probe_active_appliances().await.all_alive());
        connector
            .ngate_up
            .store(true, std::sync::atomic::Ordering::SeqCst);
        connector
            .main_up
            .store(false, std::sync::atomic::Ordering::SeqCst);
        assert!(!manager.probe_active_appliances().await.all_alive());
    }

    #[tokio::test]
    async fn ngate_outage_does_not_degrade_or_restart_main_bottle() {
        let data = tempfile::tempdir().unwrap();
        let registry = registry_with(&env_profile("office-a", "wg.conf"));
        let mut ngate = env_profile("office-ngate", "console_client.ini");
        ngate.vpn = VpnConfig::Env {
            protocol: TunnelProtocol::Ngate,
            config: "console_client.ini".to_string(),
            otp: false,
        };
        registry
            .write()
            .unwrap()
            .upsert(full_profile_of(&ngate, None));
        let connector = Arc::new(ProbeConnector::default());
        connector
            .main_up
            .store(true, std::sync::atomic::Ordering::SeqCst);
        connector
            .ngate_up
            .store(false, std::sync::atomic::Ordering::SeqCst);
        let manager = BottleManager::new(registry, data.path().to_path_buf(), connector);
        for id in ["office-a", "office-ngate"] {
            manager.runtime.lock().await.insert(
                id.to_string(),
                Runtime {
                    state: BottleState::Up,
                    generation: 1,
                    health_degraded: false,
                    listeners: None,
                    tasks: JoinSet::new(),
                },
            );
        }

        manager.health_pass().await;

        let runtime = manager.runtime.lock().await;
        let main = runtime
            .get("office-a")
            .expect("Main-бутылка осталась в runtime");
        assert!(matches!(&main.state, BottleState::Up));
        assert!(!main.health_degraded);
        let ngate = runtime
            .get("office-ngate")
            .expect("NGate-бутылка осталась в runtime");
        assert!(matches!(&ngate.state, BottleState::Degraded { .. }));
        assert!(ngate.health_degraded);
    }

    #[tokio::test]
    async fn returned_ngate_recovers_while_main_is_still_down() {
        let data = tempfile::tempdir().unwrap();
        let registry = registry_with(&env_profile("office-a", "wg.conf"));
        let mut ngate = env_profile("office-ngate", "console_client.ini");
        ngate.vpn = VpnConfig::Env {
            protocol: TunnelProtocol::Ngate,
            config: "console_client.ini".to_string(),
            otp: false,
        };
        registry
            .write()
            .unwrap()
            .upsert(full_profile_of(&ngate, None));
        let connector = Arc::new(ProbeConnector::default());
        connector
            .main_up
            .store(true, std::sync::atomic::Ordering::SeqCst);
        connector
            .ngate_up
            .store(false, std::sync::atomic::Ordering::SeqCst);
        let mut manager =
            BottleManager::new(registry, data.path().to_path_buf(), connector.clone());
        manager.resilience.reconnect_backoff = vec![Duration::ZERO];
        for id in ["office-a", "office-ngate"] {
            manager.runtime.lock().await.insert(
                id.to_string(),
                Runtime {
                    state: BottleState::Up,
                    generation: 1,
                    health_degraded: false,
                    listeners: None,
                    tasks: JoinSet::new(),
                },
            );
        }
        manager.health_pass().await;
        assert!(manager.runtime.lock().await["office-ngate"].health_degraded);

        connector
            .main_up
            .store(false, std::sync::atomic::Ordering::SeqCst);
        connector
            .ngate_up
            .store(true, std::sync::atomic::Ordering::SeqCst);
        manager.health_pass().await;

        let runtime = manager.runtime.lock().await;
        assert!(matches!(runtime["office-ngate"].state, BottleState::Up));
        assert!(!runtime["office-ngate"].health_degraded);
        assert!(runtime["office-a"].health_degraded);
        drop(runtime);
        assert!(
            connector
                .status_protocols
                .lock()
                .unwrap()
                .contains(&TunnelProtocol::Ngate),
            "вернувшийся NGate должен опрашиваться независимо от Main"
        );
    }

    struct UnusedWsl;

    #[async_trait]
    impl WslRunner for UnusedWsl {
        async fn run(&self, _args: &[&str], _stdin: Option<Vec<u8>>) -> io::Result<String> {
            panic!("при отсутствии NGate rootfs WSL не должен запускаться")
        }
    }

    #[tokio::test]
    async fn missing_ngate_rootfs_has_actionable_error() {
        let data = tempfile::tempdir().unwrap();
        let connector = RealAgentConnect::new(
            Arc::new(UnusedWsl),
            data.path().to_path_buf(),
            data.path().join("pogrebok-rootfs.tar.gz"),
            Duration::ZERO,
        );
        let error = match connector.connect_for(TunnelProtocol::Ngate).await {
            Ok(_) => panic!("NGate не должен запускаться без своего rootfs"),
            Err(error) => error.to_string(),
        };
        assert!(error.contains("pogrebok-ngate-rootfs.tar.gz"));
        assert!(error.contains("build-ngate-rootfs.sh"));
    }

    #[tokio::test]
    async fn relay_task_death_degrades_bottle_with_reason() {
        let data = tempfile::tempdir().unwrap();
        let registry = registry_with(&env_profile("office-a", "wg.conf"));
        let fake = FakeAgent::spawn(UpBehavior::Ready).await;
        let manager = Arc::new(
            BottleManager::new(registry, data.path().to_path_buf(), Arc::new(fake.clone()))
                .with_relay_serve(Arc::new(|_listener, _target| {
                    // Фейк-релей: акцепт-цикл падает сразу (модель смерти
                    // слушателя); исходный слушатель жив в рантайме.
                    Box::pin(async {
                        Err(std::io::Error::other("фейк: акцепт-цикл релея умер"))
                    })
                })),
        );

        manager.start("office-a").await.expect("start");

        // Задача умерла сразу после старта; health-цикл (сжатый период)
        // подбирает доклад и помечает бутылку деградированной.
        let shutdown = tokio_util::sync::CancellationToken::new();
        manager.spawn_health_loop(shutdown.clone(), Duration::from_millis(25));
        let degraded = wait_state(
            &manager,
            "office-a",
            |state| matches!(state, BottleState::Degraded { .. }),
            "деградация после смерти релея",
        )
        .await;
        shutdown.cancel();
        assert!(
            matches!(&degraded.state, BottleState::Degraded { reason } if reason.contains("релей")),
            "причина от релея: {:?}",
            degraded.state
        );
        assert!(degraded.socks5.is_some(), "порт остаётся за бутылкой");
        // Агент ни при чём: бутылка в аплаенсе жива, Down не уходил.
        assert!(fake.journal.downs().is_empty());
    }
}
