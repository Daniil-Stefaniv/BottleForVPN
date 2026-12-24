//! Полный жизненный цикл бутылок: `Up`/`Down`/`Status` (задача 11).
//!
//! [`Bottles`] объединяет слои задач 8–10 в один API control-сервера:
//! проверка id ([`netns::netns_name`] — барьер инъекций пути), слоты
//! подсетей ([`netns::SlotTable`]), namespace с relay и мостами
//! ([`netns::netns_up`]) и userspace-туннель ([`wg::tunnel_up_wg`] для
//! WireGuard, OpenVPN — spawn `openvpn` внутри namespace). Конфиг туннеля
//! и pid-файлы живут в tmpfs `/run/bottles/<id>/` и удаляются при down.
//!
//! В режиме `--boot` [`boot_cleanup`] откладывается до первого `Up`:
//! осиротевшие процессы, остатки namespaces и каталоги конфигурации удаляются
//! после инициализации сети WSL. Masquerade создаётся там же: на раннем boot
//! старое ядро WSL может зависнуть в netlink/iptables.
//!
//! Контракт конкурентности: control-сервер принимает одно соединение
//! и обрабатывает запросы последовательно (план §4.3), поэтому `up`/`down`
//! не защищают промежуточные состояния провижининга от параллельного
//! вызова с тем же id — единственный писатель.

use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use bottle_core::profile::{
    is_bare_auth_user_pass_line, openvpn_config_needs_auth, TunnelProtocol,
};
use bottle_core::protocol::{err, AgentReply, BottleStatusInfo, ForwardPort, OtpCode, UpArgs};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::otp::OtpBroker;

use crate::error::AgentError;
use crate::netns::{
    netns_down, netns_up, remove_netns_etc, run_cmd, run_in_ns, set_dns_in, set_mode, NetnsHandle,
    NetworkScope, Slot, SlotTable,
};
use crate::wg::{parse_wg_config, tunnel_child_dead, tunnel_down, tunnel_up_wg};

/// Корень tmpfs-каталогов бутылок: конфиги и pid-файлы.
const RUN_BOTTLES_ROOT: &str = "/run/bottles";
/// Внешний интерфейс аплаенса для masquerade.
const WAN_IFACE: &str = "eth0";
/// Ожидание завершения осиротевшего процесса после SIGTERM.
#[cfg(unix)]
const TERM_WAIT: Duration = Duration::from_millis(500);
/// Пауза между проверками завершения после SIGTERM.
#[cfg(unix)]
const TERM_POLL: Duration = Duration::from_millis(50);
/// Предел ожидания готовности OpenVPN (появление tun0).
const OPENVPN_WAIT: Duration = Duration::from_secs(60);
/// С интерактивным challenge добавляем до 120 с на ответ пользователя.
const OPENVPN_OTP_WAIT: Duration = Duration::from_secs(180);
/// Пауза между опросами tun0.
const OPENVPN_POLL: Duration = Duration::from_secs(1);

/// Живая бутылка в реестре: ручка namespace плюс instance-поколение
/// демона, поднявшего её ([`UpArgs::instance`]).
///
/// Поколение хранится здесь, а не в [`NetnsHandle`]: это метаданные
/// жизненного цикла демона, netns-слой о них не знает. `Down` чужого
/// поколения ([`err::STALE_INSTANCE`]) не получает ручку вовсе.
struct LiveBottle {
    /// Ресурсы network namespace бутылки.
    handle: NetnsHandle,
    /// Поколение демона, которому принадлежит бутылка.
    instance: u64,
}

struct PendingUp {
    task: JoinHandle<AgentReply>,
    events: tokio::sync::broadcast::Receiver<crate::otp::OtpChallenge>,
    cancel: CancellationToken,
    /// Поколение владельца запуска; `Down` чужого поколения не отменяет его.
    instance: u64,
}

/// Реестр живых бутылок: полный Up/Down/Status поверх слоёв 8–10.
///
/// `inner` хранит живые бутылки по идентификатору, `slots` — занятость
/// сетевых слотов. std-мьютексы с короткими критическими секциями:
/// под локом нет ни одного `await`.
pub struct Bottles {
    /// Живые бутылки по идентификатору.
    inner: Mutex<HashMap<String, LiveBottle>>,
    /// Таблица занятости слотов подсетей.
    slots: Mutex<SlotTable>,
    /// Уникальная область сетевых ресурсов этого appliance.
    network: NetworkScope,
    /// Нужна ли отложенная очистка прошлого запуска перед первым `Up`.
    cleanup_on_first_up: bool,
    /// Отложенная очистка выполняется один раз, без гонок параллельных `Up`.
    cleanup_done: Mutex<bool>,
    /// Запуск, остановленный на фактическом challenge, продолжается SubmitOtp.
    pending_up: tokio::sync::Mutex<HashMap<String, PendingUp>>,
    /// Интерактивные адаптеры как запускающихся, так и живых бутылок.
    otp: Mutex<HashMap<String, Arc<OtpBroker>>>,
}

impl Bottles {
    /// Создаёт пустой реестр основного appliance без boot-очистки.
    pub fn new() -> Self {
        Self::new_in(NetworkScope::Main)
    }

    /// Создаёт пустой реестр в области конкретного appliance.
    pub fn new_in(network: NetworkScope) -> Self {
        Self {
            inner: Mutex::new(HashMap::new()),
            slots: Mutex::new(SlotTable::new(network)),
            network,
            cleanup_on_first_up: false,
            cleanup_done: Mutex::new(false),
            pending_up: tokio::sync::Mutex::new(HashMap::new()),
            otp: Mutex::new(HashMap::new()),
        }
    }

    /// Реестр production-режима `--boot` основного appliance: очистка
    /// откладывается до первого `Up`, чтобы не выполнять netlink/iptables
    /// на раннем старте WSL.
    pub fn with_boot_cleanup() -> Self {
        Self::with_boot_cleanup_in(NetworkScope::Main)
    }

    /// Реестр production-режима `--boot` в области конкретного appliance.
    pub fn with_boot_cleanup_in(network: NetworkScope) -> Self {
        Self {
            cleanup_on_first_up: true,
            ..Self::new_in(network)
        }
    }

    /// Помещает «живую» бутылку в реестр без провижининга — тестовый
    /// шов для проверки instance-семантики `Down` без root и namespaces
    /// (unit-тесты `bottles`/`control`; root-стенды поднимают настоящие
    /// бутылки через `up`).
    #[cfg(test)]
    pub fn insert_for_test(&self, id: &str, instance: u64) {
        lock(&self.inner).insert(
            id.to_string(),
            LiveBottle {
                handle: dummy_handle(id),
                instance,
            },
        );
    }

    /// Начинает запуск. Для интерактивного OpenVPN/OpenConnect `Up` может
    /// вернуть промежуточный `OtpRequested`; задача и ресурсы остаются в pending.
    pub async fn start(self: &Arc<Self>, args: UpArgs) -> AgentReply {
        if !args.otp {
            return self.up(args).await;
        }
        if !args.protocol.supports_otp() {
            return error_reply(
                err::BAD_REQUEST,
                "интерактивный второй фактор поддерживается адаптерами OpenVPN/Pritunl \
                 и OpenConnect/Cisco AnyConnect; отключите эту опцию для выбранного протокола",
            );
        }
        if lock(&self.inner).contains_key(&args.id) || lock(&self.otp).contains_key(&args.id) {
            return error_reply(err::ALREADY_UP, &format!("бутылка {} уже поднята", args.id));
        }

        let broker = Arc::new(OtpBroker::new(&args.id));
        let events = broker.subscribe();
        let cancel = CancellationToken::new();
        lock(&self.otp).insert(args.id.clone(), Arc::clone(&broker));
        let this = Arc::clone(self);
        let task_args = args.clone();
        let task_broker = Arc::clone(&broker);
        let task_cancel = cancel.clone();
        let task = tokio::spawn(async move {
            this.up_inner(task_args, Some(task_broker), task_cancel)
                .await
        });
        self.pending_up.lock().await.insert(
            args.id.clone(),
            PendingUp {
                task,
                events,
                cancel,
                instance: args.instance,
            },
        );
        self.drive_pending(&args.id).await
    }

    /// Ответ на challenge либо продолжает первоначальный Up, либо будит
    /// management-адаптер уже работающего OpenVPN.
    pub async fn submit_otp(
        self: &Arc<Self>,
        id: &str,
        request_id: u64,
        code: OtpCode,
    ) -> AgentReply {
        let Some(broker) = lock(&self.otp).get(id).cloned() else {
            return error_reply(err::NOT_FOUND, "интерактивная бутылка не найдена");
        };
        if let Err(message) = broker.submit(request_id, code) {
            return error_reply(err::BAD_REQUEST, &message);
        }
        if self.pending_up.lock().await.contains_key(id) {
            self.drive_pending(id).await
        } else {
            AgentReply::Ok
        }
    }

    pub async fn cancel_otp(self: &Arc<Self>, id: &str, request_id: u64) -> AgentReply {
        let Some(broker) = lock(&self.otp).get(id).cloned() else {
            return error_reply(err::NOT_FOUND, "интерактивная бутылка не найдена");
        };
        if let Err(message) = broker.cancel(request_id) {
            return error_reply(err::BAD_REQUEST, &message);
        }
        let cancel = {
            let pending = self.pending_up.lock().await;
            pending.get(id).map(|session| session.cancel.clone())
        };
        if let Some(cancel) = cancel {
            cancel.cancel();
            return self.drive_pending(id).await;
        }

        // Повторная MFA у работающего OpenVPN: management-адаптер завершается
        // после отмены, поэтому оставлять туннель без обработчика нельзя.
        // Отмена подключения проходит обычный Down своего поколения.
        let instance = lock(&self.inner).get(id).map(|entry| entry.instance);
        match instance {
            Some(instance) => self.down(id, instance).await,
            None => AgentReply::Ok,
        }
    }

    /// Короткий poll не удерживает единственное control-соединение агента.
    pub fn poll_otp(&self, id: &str) -> AgentReply {
        let challenge = lock(&self.otp).get(id).and_then(|broker| broker.current());
        match challenge {
            Some(challenge) => AgentReply::OtpRequested {
                id: challenge.id,
                request_id: challenge.request_id,
                prompt: challenge.prompt,
            },
            None => AgentReply::Ok,
        }
    }

    async fn drive_pending(&self, id: &str) -> AgentReply {
        enum Progress {
            Challenge(crate::otp::OtpChallenge),
            Finished(AgentReply),
            Again,
        }
        loop {
            let progress = {
                let mut pending = self.pending_up.lock().await;
                let Some(session) = pending.get_mut(id) else {
                    return error_reply(err::NOT_FOUND, "ожидающий запуск не найден");
                };
                tokio::select! {
                    result = &mut session.task => {
                        let reply = match result {
                            Ok(reply) => reply,
                            Err(error) => error_reply(
                                err::TUNNEL_FAILED,
                                &format!("задача запуска завершилась аварийно: {error}"),
                            ),
                        };
                        Progress::Finished(reply)
                    }
                    event = session.events.recv() => match event {
                        Ok(challenge) => Progress::Challenge(challenge),
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => Progress::Again,
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                            Progress::Finished(error_reply(
                                err::TUNNEL_FAILED,
                                "канал интерактивного запуска неожиданно закрыт",
                            ))
                        }
                    }
                }
            };
            match progress {
                Progress::Again => {}
                Progress::Challenge(challenge) => {
                    return AgentReply::OtpRequested {
                        id: challenge.id,
                        request_id: challenge.request_id,
                        prompt: challenge.prompt,
                    };
                }
                Progress::Finished(reply) => {
                    self.pending_up.lock().await.remove(id);
                    if !matches!(reply, AgentReply::Ready { .. }) {
                        lock(&self.otp).remove(id);
                    }
                    return reply;
                }
            }
        }
    }

    /// Поднимает бутылку по аргументам `Up`: namespace + relay + мосты +
    /// туннель. Успех — [`AgentReply::Ready`]; любая неудача — полный
    /// разбор сделанного и [`AgentReply::Error`] с кодом
    /// [`map_agent_error`].
    ///
    /// Порядок (предписан): барьер id; живой id → `ALREADY_UP` (поколение
    /// живой бутылки не перезаписывается — её `Down` останется за
    /// владельцем); выделение слота; `set_dns` (до туннеля — DNS-endpoint
    /// WireGuard резолвится в namespace через `/etc/netns/<ns>/resolv.conf`);
    /// `netns_up`; конфиг в tmpfs; туннель; `Ready`. Поколение
    /// [`UpArgs::instance`] сохраняется вместе с бутылкой.
    pub async fn up(&self, args: UpArgs) -> AgentReply {
        self.up_inner(args, None, CancellationToken::new()).await
    }

    async fn up_inner(
        &self,
        args: UpArgs,
        otp: Option<Arc<OtpBroker>>,
        cancel: CancellationToken,
    ) -> AgentReply {
        // Барьер идентификатора: id попадает в пути /run/netns, /etc/netns
        // и /run/bottles — "../evil" отсекается до любых обращений к системе.
        if let Err(error) = self.network.netns_name(&args.id) {
            return map_agent_error(error);
        }
        if lock(&self.inner).contains_key(&args.id) {
            return error_reply(err::ALREADY_UP, &format!("бутылка {} уже поднята", args.id));
        }
        let slot = match lock(&self.slots).alloc() {
            Ok(slot) => slot,
            Err(error) => return map_agent_error(error),
        };

        match self.provision(&args, slot, otp, cancel).await {
            Ok(()) => AgentReply::Ready { id: args.id },
            Err(error) => {
                lock(&self.slots).free(slot.idx);
                map_agent_error(error)
            }
        }
    }

    /// Опускает бутылку СВОЕГО поколения: туннель, namespace (с relay
    /// и мостами), слот, tmpfs-каталог.
    ///
    /// Отсутствующий id — [`err::NOT_FOUND`]. `instance`, не равный
    /// сохранённому с бутылкой поколению, — [`err::STALE_INSTANCE`]:
    /// бутылку не трогаем вовсе (защита от TOCTOU «Down проигравшего
    /// рестарта убивает живую бутылку победителя», протокол v2).
    pub async fn down(&self, id: &str, instance: u64) -> AgentReply {
        if let Err(error) = self.network.netns_name(id) {
            return map_agent_error(error);
        }
        // Pending Up ещё не в inner, но владеет слотом и namespace.
        // Down своего поколения обязан отменить его, чужого — не трогать.
        let pending = self.pending_up.lock().await;
        if let Some(session) = pending.get(id) {
            if session.instance != instance {
                let stored = session.instance;
                return error_reply(
                    err::STALE_INSTANCE,
                    &format!(
                        "запуск бутылки {id} принадлежит поколению {stored}, запрос — {instance}; \
                         запуск не тронут"
                    ),
                );
            }
            let cancel = session.cancel.clone();
            drop(pending);
            let broker = lock(&self.otp).get(id).cloned();
            if let Some(broker) = broker {
                if let Some(challenge) = broker.current() {
                    let _ = broker.cancel(challenge.request_id);
                }
            }
            cancel.cancel();
            let _ = self.drive_pending(id).await;
            lock(&self.otp).remove(id);
            return AgentReply::Ok;
        }
        drop(pending);
        // Проверка и вынимание — под одним локом: чужое поколение
        // возвращает ручку в реестр атомарно, бутылка остаётся живой.
        let mut inner = lock(&self.inner);
        let entry = match inner.remove(id) {
            Some(entry) => entry,
            None => {
                return error_reply(err::NOT_FOUND, &format!("бутылка {id} не найдена"));
            }
        };
        if entry.instance != instance {
            let stored = entry.instance;
            inner.insert(id.to_string(), entry);
            drop(inner);
            return error_reply(
                err::STALE_INSTANCE,
                &format!(
                    "бутылка {id} принадлежит поколению {stored}, запрос — {instance}; \
                     бутылка не тронута"
                ),
            );
        }
        drop(inner);
        lock(&self.otp).remove(id);

        let mut handle = entry.handle;
        let slot_idx = handle.slot.idx;
        let run_dir = bottle_run_dir(id);
        tunnel_down(&mut handle);
        let outcome = netns_down(handle);
        lock(&self.slots).free(slot_idx);
        remove_run_dir(&run_dir);
        match outcome {
            Ok(()) => AgentReply::Ok,
            Err(error) => map_agent_error(error),
        }
    }

    /// Статус бутылок: одна (`Some`) или все (`None`); вывод
    /// детерминирован (сортировка по id). Завершившийся туннель и потерянная
    /// veth-пара больше не выдаются за работающую бутылку: health-цикл
    /// демона перезапустит её вместо ложного `up` без трафика.
    pub fn status(&self, id: Option<&str>) -> Vec<BottleStatusInfo> {
        let mut bottles: Vec<BottleStatusInfo> = lock(&self.inner)
            .iter_mut()
            .filter(|(bottle_id, _)| id.is_none_or(|wanted| bottle_id.as_str() == wanted))
            .map(|(bottle_id, live)| {
                let tunnel_dead = live.handle.tunnel_child.as_mut().is_some_and(|child| {
                    child
                        .try_wait()
                        .map(|status| status.is_some())
                        .unwrap_or(true)
                });
                let data_plane_error = if !tunnel_dead && live.handle.tunnel_child.is_some() {
                    data_plane_alive(&live.handle).err()
                } else {
                    None
                };
                BottleStatusInfo {
                    id: bottle_id.clone(),
                    state: if tunnel_dead || data_plane_error.is_some() {
                        "down"
                    } else {
                        "up"
                    }
                    .to_string(),
                    detail: if tunnel_dead {
                        Some("процесс туннеля завершился".to_string())
                    } else {
                        data_plane_error.map(|error| {
                            tracing::warn!(
                                id = %bottle_id,
                                %error,
                                "проверка data-plane бутылки не удалась"
                            );
                            format!("сбой проверки data-plane: {error}")
                        })
                    },
                }
            })
            .collect();
        bottles.sort_by(|a, b| a.id.cmp(&b.id));
        bottles
    }

    /// Поднимает ресурсы бутылки после выделения слота.
    ///
    /// Слот освобождает вызывающий [`Bottles::up`] при любой ошибке;
    /// эта функция отвечает за teardown всего, что успела создать сама
    /// (после успешного `netns_up` — полный down-путь).
    async fn provision(
        &self,
        args: &UpArgs,
        slot: Slot,
        otp: Option<Arc<OtpBroker>>,
        cancel: CancellationToken,
    ) -> Result<(), AgentError> {
        // Не на раннем boot: старое inbox-WSL ядро может надолго заблокировать
        // netlink/iptables до инициализации сети. Первый Up происходит после
        // handshake, когда eth0 уже готов; повторные вызовы NAT идемпотентны.
        self.cleanup_before_first_up();
        ensure_masquerade(self.network)?;

        // DNS до namespace и туннеля: bind-mount resolv.conf применяется
        // каждым `ip netns exec`, getent внутри ns должен видеть новый
        // сервер ещё на резолве endpoint.
        if let Err(error) = set_dns_in(self.network, &args.id, args.dns) {
            // set_dns мог оставить каталог /etc/netns/<ns> — убираем.
            if let Ok(ns_name) = self.network.netns_name(&args.id) {
                remove_netns_etc(&ns_name);
            }
            return Err(error);
        }

        let mut handle = netns_up(&slot, &args.id, &args.forwards, args.socks5_port).await?;
        let result = match launch_tunnel(&mut handle, args, otp, cancel).await {
            Ok(()) => validate_forward_dns(&handle, &args.forwards),
            Err(error) => Err(error),
        };
        match result {
            Ok(()) => self.commit_to_registry(handle, &args.id, args.instance),
            Err(error) => {
                tracing::warn!(id = %args.id, %error, "провижининг не удался, разбираю бутылку");
                teardown(handle);
                Err(error)
            }
        }
    }

    /// Выполняет boot-очистку один раз перед первым сетевым `Up`.
    /// Мьютекс удерживается синхронно: параллельный `Up` ждёт завершения,
    /// а не запускает вторую очистку и не гонится с первой настройкой.
    fn cleanup_before_first_up(&self) {
        if !self.cleanup_on_first_up {
            return;
        }
        let mut done = lock(&self.cleanup_done);
        if *done {
            return;
        }
        boot_cleanup(self.network);
        *done = true;
    }

    /// Финальная вставка бутылки в реестр ПОД ЛОКОМ с перепроверкой
    /// (TOCTOU, рулинг M3-бэклога): между барьером `contains_key` в
    /// [`Bottles::up`] и концом провижининга (десятки секунд туннеля)
    /// параллельный `up` того же id мог выиграть. Победитель уже в
    /// реестре — проигравший разбирает СВОЁ (teardown) и отвечает
    /// [`AgentError::BadInstance`]; бутылка победителя не трогается.
    fn commit_to_registry(
        &self,
        handle: NetnsHandle,
        id: &str,
        instance: u64,
    ) -> Result<(), AgentError> {
        let mut inner = lock(&self.inner);
        if inner.contains_key(id) {
            drop(inner);
            tracing::warn!(
                id,
                instance,
                "параллельный up выиграл гонку: разбираю проигравшего"
            );
            teardown(handle);
            return Err(AgentError::BadInstance { id: id.to_string() });
        }
        inner.insert(id.to_string(), LiveBottle { handle, instance });
        Ok(())
    }
}

impl Default for Bottles {
    fn default() -> Self {
        Self::new()
    }
}

/// Проверяет оба конца veth-пары живой бутылки. Сам процесс VPN может
/// пережить удаление интерфейса конкурирующим агентом, поэтому `try_wait`
/// для data-plane недостаточно. Ошибки внешней и внутренней проверок не
/// схлопываются в bool: `ip netns exec` может не войти в namespace даже при
/// существующем veth, и это нужно различать при восстановлении.
fn data_plane_alive(handle: &NetnsHandle) -> Result<(), AgentError> {
    let (peer, inner) = handle.slot.veth_names();
    probe_data_plane(
        || run_cmd("ip", &["link", "show", "dev", &peer]).map(|_| ()),
        || run_cmd("ip", &netns_link_show_args(&handle.ns_name, &inner)).map(|_| ()),
    )
}

fn netns_link_show_args<'a>(ns_name: &'a str, inner: &'a str) -> [&'a str; 8] {
    ["netns", "exec", ns_name, "ip", "link", "show", "dev", inner]
}

fn probe_data_plane(
    host_probe: impl FnOnce() -> Result<(), AgentError>,
    inner_probe: impl FnOnce() -> Result<(), AgentError>,
) -> Result<(), AgentError> {
    host_probe()?;
    inner_probe()
}

/// Проверяет DNS-цели пробросов ПОСЛЕ подъёма VPN: корпоративный DNS может
/// стать доступным только теперь. IP-адреса пропускаются. Без этой проверки
/// GUI показывал up, а RDP лишь молча получал закрытое соединение.
fn validate_forward_dns(handle: &NetnsHandle, forwards: &[ForwardPort]) -> Result<(), AgentError> {
    for forward in forwards {
        let Some((raw_host, _)) = forward.target.rsplit_once(':') else {
            continue; // Формат уже проверен валидатором профиля.
        };
        let host = raw_host.trim_start_matches('[').trim_end_matches(']');
        if host.parse::<std::net::IpAddr>().is_ok() {
            continue;
        }
        run_in_ns(&handle.ns_name, &["timeout", "8", "getent", "hosts", host]).map_err(|_| {
            AgentError::TunnelFailed(format!(
                "DNS-имя «{host}» из TCP-проброса не разрешается внутри бутылки. \
                 Укажите корпоративный DNS в настройках бутылки или замените цель на IP-адрес"
            ))
        })?;
    }
    Ok(())
}

/// Поднимает туннель бутылки по протоколу из аргументов и пишет
/// конфиг + pid-файлы в tmpfs `/run/bottles/<id>/`.
async fn launch_tunnel(
    handle: &mut NetnsHandle,
    args: &UpArgs,
    otp: Option<Arc<OtpBroker>>,
    cancel: CancellationToken,
) -> Result<(), AgentError> {
    let run_dir = bottle_run_dir(&args.id);
    create_run_dir(&run_dir)?;
    // pid relay — сразу: агент может погибнуть во время долгого ожидания
    // туннеля, boot_cleanup должен найти процесс.
    write_pid_file(&run_dir.join("pid-relay"), handle.relay_child.id())?;

    match args.protocol {
        TunnelProtocol::WireGuard => {
            write_secret_file(&run_dir.join("wg.conf"), &args.config)?;
            let parsed = parse_wg_config(&args.config)?;
            tunnel_up_wg(handle, parsed).await?;
        }
        TunnelProtocol::OpenVpn => {
            let config_path = run_dir.join("openvpn.conf");
            let config = prepare_openvpn_config(args, &run_dir)?;
            let config = pin_openvpn_remotes(&config);
            write_secret_file(&config_path, &config)?;
            openvpn_up(handle, &config_path, args, otp, cancel).await?;
        }
        TunnelProtocol::OpenConnect
        | TunnelProtocol::Openfortivpn
        | TunnelProtocol::SnxRs
        | TunnelProtocol::Ngate => {
            let spec = crate::connectors::prepare(args, &run_dir)?;
            crate::connectors::launch(handle, spec, otp, cancel).await?;
        }
    }

    if let Some(child) = &handle.tunnel_child {
        write_pid_file(&run_dir.join("pid-tunnel"), child.id())?;
    }
    Ok(())
}

/// Предварительно разрешает hostname в директивах OpenVPN `remote` через
/// default namespace аплаенса и подставляет IPv4 во временный рабочий конфиг.
///
/// DNS, заданный бутылке, может быть внутренним сервером за VPN. Он нужен
/// ресурсам после подключения, но не может разрешить адрес самого шлюза до
/// создания туннеля. Исходный профиль не меняется; при следующем старте имя
/// разрешается заново. Неразрешённые имена и уже числовые адреса сохраняются —
/// OpenVPN оставляет собственную диагностику и поведение reconnect.
fn pin_openvpn_remotes(config: &str) -> String {
    pin_openvpn_remotes_using(config, resolve_openvpn_remote)
}

/// Тестовый шов production-кэша DNS: системный resolver заменён замыканием.
fn pin_openvpn_remotes_using(
    config: &str,
    mut resolve: impl FnMut(&str) -> Option<std::net::Ipv4Addr>,
) -> String {
    let mut cache = HashMap::<String, Option<std::net::Ipv4Addr>>::new();
    pin_openvpn_remotes_with(config, |host| {
        if let Some(cached) = cache.get(host) {
            return *cached;
        }
        let resolved = resolve(host);
        cache.insert(host.to_string(), resolved);
        resolved
    })
}

/// Тестовый шов для [`pin_openvpn_remotes`]: DNS заменён замыканием.
fn pin_openvpn_remotes_with(
    config: &str,
    mut resolve: impl FnMut(&str) -> Option<std::net::Ipv4Addr>,
) -> String {
    let mut out = String::with_capacity(config.len());
    for line in config.split_inclusive('\n') {
        let Some((start, end)) = openvpn_remote_host_span(line) else {
            out.push_str(line);
            continue;
        };
        let host = &line[start..end];
        if host.parse::<std::net::IpAddr>().is_ok() {
            out.push_str(line);
            continue;
        }
        match resolve(host) {
            Some(ip) => {
                out.push_str(&line[..start]);
                out.push_str(&ip.to_string());
                out.push_str(&line[end..]);
            }
            None => out.push_str(line),
        }
    }
    out
}

/// Разрешает hostname именно в default namespace, а не внутри бутылки.
fn resolve_openvpn_remote(host: &str) -> Option<std::net::Ipv4Addr> {
    let output = run_cmd("getent", &["hosts", host]).ok()?;
    output
        .lines()
        .filter_map(|line| line.split_whitespace().next())
        .find_map(|address| address.parse().ok())
}

/// Диапазон второго аргумента `remote` с сохранением пробелов, порта,
/// протокола, inline-комментария и перевода строки.
fn openvpn_remote_host_span(line: &str) -> Option<(usize, usize)> {
    let mut tokens = Vec::new();
    let mut start = None;
    for (index, ch) in line.char_indices() {
        if ch.is_whitespace() {
            if let Some(token_start) = start.take() {
                tokens.push((token_start, index));
                if tokens.len() == 2 {
                    break;
                }
            }
        } else if start.is_none() {
            start = Some(index);
        }
    }
    if tokens.len() < 2 {
        if let Some(token_start) = start.take() {
            tokens.push((token_start, line.len()));
        }
    }
    if tokens.len() < 2 || !line[tokens[0].0..tokens[0].1].eq_ignore_ascii_case("remote") {
        return None;
    }
    let host = tokens[1];
    (!line[host.0..host.1].starts_with('#')).then_some(host)
}

/// Готовит конфиг OpenVPN к записи в `run_dir`: находит голый
/// `auth-user-pass` (без файла-аргумента) и переписывает его на файл
/// `auth.txt` рядом с конфигом (две строки «логин/пароль», права 0600),
/// добавляя `auth-nocache` — при `resolv-retry infinite` openvpn
/// перечитывает креды при реконнектах, stdin-пайп их не пережил бы.
///
/// Голый `auth-user-pass` без переданных кредов — понятная ошибка, а не
/// мгновенный exit openvpn («could not read Auth username from stdin»:
/// stdin агента закрыт). Конфиг, где `auth-user-pass` уже ссылается на
/// файл, не трогается — его содержимое на ответственности пользователя.
fn prepare_openvpn_config(args: &UpArgs, run_dir: &Path) -> Result<String, AgentError> {
    let needs_auth = openvpn_config_needs_auth(&args.config);
    if !needs_auth && !args.otp {
        return Ok(args.config.clone());
    }
    if needs_auth && (args.username.is_none() || args.password.is_none()) {
        return Err(AgentError::InvalidConfig(format!(
            "конфиг OpenVPN требует авторизацию (auth-user-pass) — \
             задайте логин и пароль при запуске: bottle start {}",
            args.id
        )));
    }

    if args.otp {
        let socket = crate::openvpn::management_socket(run_dir);
        let socket = socket
            .to_str()
            .ok_or_else(|| AgentError::InvalidConfig("путь management socket не UTF-8".into()))?;
        let mut out = String::with_capacity(args.config.len() + 160);
        // Рабочий конфиг получает один известный агенту management endpoint.
        // Пользовательский auth-retry none несовместим с динамическим CRV1.
        for line in args.config.lines() {
            let directive = line.split_whitespace().next().unwrap_or("");
            if matches!(
                directive,
                "management" | "management-query-passwords" | "auth-retry"
            ) {
                continue;
            }
            out.push_str(line);
            out.push('\n');
        }
        out.push_str(&format!(
            "management {socket} unix\nmanagement-query-passwords\nauth-retry interact\n"
        ));
        if !args
            .config
            .lines()
            .any(|line| line.split_whitespace().next() == Some("auth-nocache"))
        {
            out.push_str("auth-nocache\n");
        }
        return Ok(out);
    }

    let (Some(username), Some(password)) = (&args.username, &args.password) else {
        return Err(AgentError::InvalidConfig(
            "для OpenVPN не переданы логин и пароль".into(),
        ));
    };
    let auth_path = run_dir.join("auth.txt");
    write_secret_file(&auth_path, &format!("{username}\n{password}\n"))?;

    let auth_arg = auth_path
        .to_str()
        .ok_or_else(|| AgentError::InvalidConfig("путь auth-файла не UTF-8".into()))?;
    let mut out = String::with_capacity(args.config.len() + 64);
    for line in args.config.lines() {
        if is_bare_auth_user_pass_line(line) {
            out.push_str("auth-user-pass ");
            out.push_str(auth_arg);
        } else {
            out.push_str(line);
        }
        out.push('\n');
    }
    if !args
        .config
        .lines()
        .any(|line| line.split_whitespace().next() == Some("auth-nocache"))
    {
        out.push_str("auth-nocache\n");
    }
    Ok(out)
}

/// Поднимает OpenVPN-туннель внутри namespace бутылки.
///
/// Конфиг уже записан в `config_path` (общая файловая система — процесс
/// в namespace видит тот же файл). Вывод openvpn пишется в
/// `openvpn.log` рядом с конфигом: при ранней смерти процесса его хвост
/// попадает в текст ошибки (иначе «завершился до создания tun0» не
/// диагностируется — stdio агента пользователь не видит, 0.2.5).
/// Готовность — появление интерфейса `tun0` (≤60 с, шаг 1 с): поллинг
/// `ip link show tun0`; смерть процесса и таймаут —
/// [`AgentError::TunnelFailed`].
async fn openvpn_up(
    handle: &mut NetnsHandle,
    config_path: &Path,
    args: &UpArgs,
    otp: Option<Arc<OtpBroker>>,
    cancel: CancellationToken,
) -> Result<(), AgentError> {
    let ns = handle.ns_name.clone();
    let config = config_path
        .to_str()
        .ok_or_else(|| AgentError::InvalidConfig("путь конфига openvpn не UTF-8".into()))?
        .to_string();
    let log_path = config_path.with_file_name("openvpn.log");

    let log_file = std::fs::File::create(&log_path)
        .map_err(|e| AgentError::TunnelFailed(format!("не удалось создать лог openvpn: {e}")))?;
    let log_err = log_file
        .try_clone()
        .map_err(|e| AgentError::TunnelFailed(format!("не удалось открыть лог openvpn: {e}")))?;
    let child = Command::new("ip")
        .args([
            "netns",
            "exec",
            &ns,
            "openvpn",
            "--config",
            &config,
            "--dev",
            "tun0",
            "--dev-type",
            "tun",
        ])
        .stdout(log_file)
        .stderr(log_err)
        .spawn()?;
    handle.tunnel_child = Some(child);
    if let Some(broker) = otp {
        let socket = crate::openvpn::management_socket(config_path.parent().ok_or_else(|| {
            AgentError::InvalidConfig("у конфига OpenVPN нет родительского каталога".into())
        })?);
        handle.bridge_tasks.spawn(crate::openvpn::run_management(
            socket,
            args.username.clone().unwrap_or_default(),
            args.password.clone().unwrap_or_default(),
            broker,
            cancel.clone(),
        ));
    }

    let wait = if args.otp {
        OPENVPN_OTP_WAIT
    } else {
        OPENVPN_WAIT
    };
    let deadline = Instant::now() + wait;
    loop {
        if cancel.is_cancelled() {
            return Err(AgentError::TunnelFailed(
                "запуск OpenVPN отменён: одноразовый код не передан".to_string(),
            ));
        }
        if run_in_ns(&ns, &["ip", "link", "show", "tun0"]).is_ok() {
            return Ok(());
        }
        if tunnel_child_dead(handle) {
            return Err(AgentError::TunnelFailed(format!(
                "процесс openvpn завершился до создания tun0{}",
                openvpn_log_hint(&log_path)
            )));
        }
        if Instant::now() + OPENVPN_POLL > deadline {
            return Err(AgentError::TunnelFailed(format!(
                "интерфейс tun0 не появился за {} с{}",
                wait.as_secs(),
                openvpn_log_hint(&log_path)
            )));
        }
        tokio::time::sleep(OPENVPN_POLL).await;
    }
}

/// Хвост лога openvpn для текста ошибки: последние ≤8 непустых строк;
/// пустая строка-подсказка, если лог прочитать не удалось или он пуст.
fn openvpn_log_hint(log_path: &Path) -> String {
    let Ok(text) = std::fs::read_to_string(log_path) else {
        return String::new();
    };
    let lines: Vec<&str> = text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect();
    if lines.is_empty() {
        return String::new();
    }
    let tail = lines[lines.len().saturating_sub(8)..].join("\n");
    format!(". Последние строки лога openvpn:\n{tail}")
}

/// Полный разбор бутылки по down-пути (используется при неудаче up):
/// туннель → namespace (relay, мосты) → tmpfs-каталог.
fn teardown(mut handle: NetnsHandle) {
    let run_dir = bottle_run_dir(&handle.id);
    tunnel_down(&mut handle);
    if let Err(error) = netns_down(handle) {
        tracing::warn!(%error, "не удалось полностью разобрать бутылку после неудачи");
    }
    remove_run_dir(&run_dir);
}

/// Приводит систему в чистое состояние при старте агента (`--boot`):
///
/// 1. убивает осиротевшие relay/туннели по pid-файлам `/run/bottles/*/`
///    (после падения агента их некому `kill()`); pid-файлы переживают
///    рестарт агента без перезагрузки VM, поэтому перед сигналом
///    проверяется cmdline процесса — реюзнутый чужой pid не трогается
///    ([`should_kill_pid`]);
/// 2. удаляет namespaces своей области (`bottle-*` у main,
///    `ngate-bottle-*` у NGate, с добиванием выживших процессов — живой
///    процесс удержал бы namespace после `ip netns del`);
/// 3. удаляет `/etc/netns/bottle-*` и `/run/bottles/*`.
///
/// Masquerade здесь намеренно не создаётся: он отложен до первого `Up`,
/// когда сеть WSL уже инициализирована. Идемпотентна: на пустом состоянии
/// ничего не делает. Ошибки отдельных шагов логируются и не прерывают очистку.
pub fn boot_cleanup(scope: NetworkScope) {
    kill_pidfile_orphans();
    if scope == NetworkScope::Main {
        crate::netns::clear_openconnect_gateway_routes();
    }
    delete_bottle_netns(scope);
    remove_matching_dirs(Path::new("/etc/netns"), scope.netns_prefix());
    remove_matching_dirs(Path::new(RUN_BOTTLES_ROOT), "");
}

/// Убивает процессы из pid-файлов `/run/bottles/*/pid-{relay,tunnel}` —
/// только те, чья cmdline опознана как процесс бутылки
/// ([`should_kill_pid`]): /run — tmpfs, pid-файлы переживают рестарт
/// агента без перезагрузки VM, и pid мог быть реюзнут чужим процессом.
fn kill_pidfile_orphans() {
    let Ok(entries) = fs::read_dir(RUN_BOTTLES_ROOT) else {
        return; // пустое состояние — норма
    };
    for entry in entries.flatten() {
        for pid_file in ["pid-relay", "pid-tunnel", "pid-helper"] {
            let path = entry.path().join(pid_file);
            let Ok(text) = fs::read_to_string(&path) else {
                continue;
            };
            let Ok(pid) = text.trim().parse::<i32>() else {
                tracing::warn!(file = %path.display(), "повреждённый pid-файл, пропущен");
                continue;
            };
            match read_cmdline(pid) {
                Some(cmdline) if should_kill_pid(&cmdline) => kill_orphan(pid),
                Some(cmdline) => tracing::warn!(
                    pid,
                    ?cmdline,
                    "pid из pid-файла не похож на процесс бутылки (реюз pid?) — не тронут"
                ),
                // Нет /proc или процесса — сигнал по слепому pid из файла
                // не отправляем: это чужая территория.
                None => tracing::warn!(pid, "cmdline процесса недоступна — pid не тронут"),
            }
        }
    }
}

/// Опознаёт cmdline как процесс бутылки: relay — это сам бинарник
/// агента (`bottle-agent relay --socks5-port …`: `ip netns exec`
/// выполняет команду через execvp без промежуточного процесса, см.
/// [`crate::netns`]), туннели — `wireguard-go wg<idx>`
/// ([`crate::wg::tunnel_up_wg`]) и `openvpn --config …`
/// ([`openvpn_up`]).
///
/// Прагматика (по брифингу T12): матчинг по подстроке всей cmdline,
/// без разбора argv — маркеры достаточно специфичны для аплаенса.
fn should_kill_pid(cmdline: &str) -> bool {
    cmdline.contains("bottle-agent")
        || cmdline.contains("wireguard-go")
        || cmdline.contains("openvpn")
        || cmdline.contains("openconnect")
        || cmdline.contains("openfortivpn")
        || cmdline.contains("snx-rs")
        || cmdline.contains("ngateconsoleclient")
}

/// Читает `/proc/<pid>/cmdline` (argv через NUL; NUL допустим в UTF-8,
/// поэтому lossy-конвертация меняет только экзотические байты).
/// Отсутствие `/proc` или процесса — `None`.
fn read_cmdline(pid: i32) -> Option<String> {
    let bytes = fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// SIGTERM → короткое ожидание → SIGKILL для осиротевшего процесса.
///
/// Это не дочерний процесс текущего агента: waitpid невозможен,
/// завершение отслеживается сигналом 0. Вызывающий из pid-файла
/// обязан сначала отсечь реюз pid проверкой cmdline
/// ([`should_kill_pid`]); `delete_bottle_netns` зовёт без проверки —
/// её pid'ы принадлежность namespace'у уже доказали (`ip netns pids`).
#[cfg(unix)]
fn kill_orphan(pid: i32) {
    if !pid_alive(pid) {
        return;
    }
    // SAFETY: kill(2) по конкретному pid; побочных эффектов на память нет.
    unsafe { libc::kill(pid, libc::SIGTERM) };
    let deadline = Instant::now() + TERM_WAIT;
    while pid_alive(pid) && Instant::now() < deadline {
        std::thread::sleep(TERM_POLL);
    }
    if pid_alive(pid) {
        // SAFETY: см. выше.
        unsafe { libc::kill(pid, libc::SIGKILL) };
    }
}

/// Вне unix завершение по сигналу недоступно; агент работает только
/// в Linux-аплаенсе, ветка существует для компиляции.
#[cfg(not(unix))]
fn kill_orphan(pid: i32) {
    tracing::warn!(pid, "завершение процессов не поддерживается вне unix");
}

/// Жив ли процесс (сигнал 0 — проверка без доставки).
#[cfg(unix)]
fn pid_alive(pid: i32) -> bool {
    // SAFETY: kill(2) с сигналом 0 не доставляет сигнал процессу.
    unsafe { libc::kill(pid, 0) == 0 }
}

/// Удаляет namespaces своей области из `ip netns list`.
///
/// Перед удалением добиваются процессы внутри namespace: pid-файлы
/// покрывают не всё (крах агента между spawn и записью файла), а живой
/// процесс удерживает namespace живым после `ip netns del`.
fn delete_bottle_netns(scope: NetworkScope) {
    let Ok(list) = run_cmd("ip", &["netns", "list"]) else {
        tracing::warn!("ip netns list не выполнен — namespaces не очищены");
        return;
    };
    for name in list
        .lines()
        .filter_map(|line| line.split_whitespace().next())
        .filter(|name| scope.owns_netns(name))
    {
        if let Ok(pids) = run_cmd("ip", &["netns", "pids", name]) {
            for pid in pids
                .split_whitespace()
                .filter_map(|t| t.parse::<i32>().ok())
            {
                kill_orphan(pid);
            }
        }
        if let Err(error) = run_cmd("ip", &["netns", "del", name]) {
            tracing::warn!(%error, "не удалось удалить namespace {name}");
        }
    }
}

/// Удаляет подкаталоги `root` с именами на `prefix` (пустой prefix — все).
fn remove_matching_dirs(root: &Path, prefix: &str) {
    let Ok(entries) = fs::read_dir(root) else {
        return; // нет каталога — нечего чистить
    };
    for entry in entries.flatten() {
        if entry.file_name().to_string_lossy().starts_with(prefix) {
            if let Err(error) = fs::remove_dir_all(entry.path()) {
                tracing::warn!(%error, "не удалось удалить {}", entry.path().display());
            }
        }
    }
}

/// Включает forwarding и ставит masquerade-правило подсети бутылок,
/// если его ещё нет (эквивалент `iptables -C ... || iptables -A ...`).
/// Без `ip_forward` WSL принимает пакеты из namespace, но не отправляет
/// их в eth0: VPN-сервер остаётся недоступен даже при настроенном NAT.
fn ensure_masquerade(scope: NetworkScope) -> Result<(), AgentError> {
    fs::write("/proc/sys/net/ipv4/ip_forward", "1\n")?;
    let check = [
        "-t",
        "nat",
        "-C",
        "POSTROUTING",
        "-s",
        scope.masquerade_subnet(),
        "-o",
        WAN_IFACE,
        "-j",
        "MASQUERADE",
    ];
    if run_cmd("iptables", &check).is_ok() {
        return Ok(());
    }
    let add = [
        "-t",
        "nat",
        "-A",
        "POSTROUTING",
        "-s",
        scope.masquerade_subnet(),
        "-o",
        WAN_IFACE,
        "-j",
        "MASQUERADE",
    ];
    run_cmd("iptables", &add)?;
    Ok(())
}

/// Маппинг ошибки агента в ответ `Error`: демон (задача 16) по
/// [`err::PORT_BUSY`] делает порт-ретрай, поэтому `AddrInUse` обязан
/// попадать точно в него.
pub fn map_agent_error(error: AgentError) -> AgentReply {
    let code = match &error {
        AgentError::InvalidId
        | AgentError::NoFreeSlots
        | AgentError::CommandFailed { .. }
        | AgentError::InvalidConfig(_) => err::BAD_REQUEST,
        AgentError::TunnelFailed(_) => err::TUNNEL_FAILED,
        // Проигравший гонки up: бутылка-победитель ЖИВА — семантика
        // «уже поднята» для демона честнее, чем «плохой запрос».
        AgentError::BadInstance { .. } => err::ALREADY_UP,
        AgentError::Io(e) if e.kind() == io::ErrorKind::AddrInUse => err::PORT_BUSY,
        AgentError::Io(_) => err::BAD_REQUEST,
    };
    AgentReply::Error {
        code: code.to_string(),
        message: error.to_string(),
    }
}

/// Возвращает tmpfs-каталог бутылки `/run/bottles/<id>`.
///
/// Вызывается только для id, прошедшего [`netns_name`].
fn bottle_run_dir(id: &str) -> PathBuf {
    Path::new(RUN_BOTTLES_ROOT).join(id)
}

/// Создаёт tmpfs-каталог бутылки с правами 0700 root.
fn create_run_dir(dir: &Path) -> Result<(), AgentError> {
    fs::create_dir_all(dir)?;
    set_mode(dir, 0o700)
}

/// Пишет секретный файл (конфиг туннеля) с правами 0600.
pub(crate) fn write_secret_file(path: &Path, content: &str) -> Result<(), AgentError> {
    fs::write(path, content)?;
    set_mode(path, 0o600)
}

/// Пишет pid-файл процесса бутылки.
pub(crate) fn write_pid_file(path: &Path, pid: u32) -> Result<(), AgentError> {
    fs::write(path, format!("{pid}\n"))?;
    set_mode(path, 0o600)
}

/// Удаляет tmpfs-каталог бутылки; отсутствие — не ошибка.
fn remove_run_dir(dir: &Path) {
    match fs::remove_dir_all(dir) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => tracing::warn!(%e, "не удалось удалить каталог {}", dir.display()),
    }
}

/// Блокирует мьютекс, восстанавливая данные после отравления:
/// паника в короткой критической секции не оставляет инвариантов.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Ручка namespace без реальных ресурсов для тестового шва
/// [`Bottles::insert_for_test`]: короткоживущий процесс вместо relay,
/// без туннеля и мостов.
#[cfg(test)]
fn dummy_handle(id: &str) -> NetnsHandle {
    NetnsHandle {
        id: id.to_string(),
        ns_name: format!("bottle-{id}"),
        slot: Slot::new(1),
        // «true» мгновенно завершается — down-путь получит уже мёртвый
        // процесс, kill/wait которого безопасны (ESRCH логируется).
        relay_child: Command::new("true")
            .spawn()
            .expect("запустить процесс-заглушку"),
        tunnel_child: None,
        helper_child: None,
        bridge_tasks: tokio::task::JoinSet::new(),
        openconnect_gateway: None,
    }
}

/// Собирает ответ-ошибку.
fn error_reply(code: &str, message: &str) -> AgentReply {
    AgentReply::Error {
        code: code.to_string(),
        message: message.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn map_invalid_id_is_bad_request() {
        assert_eq!(
            map_agent_error(AgentError::InvalidId).code(),
            err::BAD_REQUEST
        );
    }

    #[test]
    fn map_no_free_slots_is_bad_request() {
        assert_eq!(
            map_agent_error(AgentError::NoFreeSlots).code(),
            err::BAD_REQUEST
        );
    }

    #[test]
    fn map_command_failed_is_bad_request() {
        let error = AgentError::CommandFailed {
            command: "ip netns add bottle-x".into(),
            stderr: "File exists".into(),
        };
        let reply = map_agent_error(error);
        assert_eq!(reply.code(), err::BAD_REQUEST);
        assert!(
            reply.message().contains("ip netns add bottle-x"),
            "сообщение сохраняет контекст команды"
        );
    }

    #[test]
    fn map_invalid_config_is_bad_request() {
        let reply = map_agent_error(AgentError::InvalidConfig("нет ключа Endpoint".into()));
        assert_eq!(reply.code(), err::BAD_REQUEST);
    }

    #[test]
    fn map_tunnel_failed_is_tunnel_failed() {
        let reply = map_agent_error(AgentError::TunnelFailed("handshake не произошёл".into()));
        assert_eq!(reply.code(), err::TUNNEL_FAILED);
    }

    #[test]
    fn map_addr_in_use_is_port_busy() {
        let reply = map_agent_error(AgentError::Io(io::Error::from(io::ErrorKind::AddrInUse)));
        assert_eq!(
            reply.code(),
            err::PORT_BUSY,
            "демон делает порт-ретрай по PORT_BUSY — маппинг точный"
        );
    }

    #[test]
    fn map_other_io_is_bad_request_with_message() {
        let reply = map_agent_error(AgentError::Io(io::Error::other("отказано в доступе")));
        assert_eq!(reply.code(), err::BAD_REQUEST);
        assert!(reply.message().contains("отказано в доступе"));
    }

    // ---------------------------------------------------------------
    // pin_openvpn_remotes: DNS шлюза до входа в namespace бутылки.
    // ---------------------------------------------------------------

    #[test]
    fn openvpn_remote_is_resolved_before_entering_private_dns_namespace() {
        let config = "client\n  remote vpn.example.test 1194 udp4 # gateway\nkeepalive 10 60\n";
        let mut requested = Vec::new();

        let out = pin_openvpn_remotes_with(config, |host| {
            requested.push(host.to_string());
            Some(std::net::Ipv4Addr::new(192, 0, 2, 44))
        });

        assert_eq!(requested, ["vpn.example.test"]);
        assert_eq!(
            out,
            "client\n  remote 192.0.2.44 1194 udp4 # gateway\nkeepalive 10 60\n"
        );
    }

    #[test]
    fn openvpn_remote_resolution_preserves_numeric_and_unresolved_gateways() {
        let config = concat!(
            "remote 198.51.100.8 1194\n",
            "remote unresolved.example.test 443 tcp\n",
            "route remote_host 255.255.255.255\n"
        );

        let out = pin_openvpn_remotes_with(config, |_| None);

        assert_eq!(
            out, config,
            "при неудаче OpenVPN сохраняет исходную диагностику"
        );
    }

    #[test]
    fn openvpn_remote_resolution_caches_repeated_hostnames() {
        let config = "remote vpn.example.test 1194\nremote vpn.example.test 443\n";
        let mut calls = 0;

        let out = pin_openvpn_remotes_using(config, |host| {
            assert_eq!(host, "vpn.example.test");
            calls += 1;
            Some(std::net::Ipv4Addr::new(192, 0, 2, 44))
        });

        assert_eq!(
            calls, 1,
            "одинаковый hostname разрешается один раз за старт"
        );
        assert_eq!(out, "remote 192.0.2.44 1194\nremote 192.0.2.44 443\n");
    }

    // ---------------------------------------------------------------
    // prepare_openvpn_config: голый auth-user-pass → auth-файл.
    // ---------------------------------------------------------------

    fn openvpn_args(config: &str, creds: Option<(&str, &str)>) -> UpArgs {
        let (username, password) = match creds {
            Some((u, p)) => (Some(u.to_string()), Some(p.to_string())),
            None => (None, None),
        };
        UpArgs {
            id: "office-a".to_string(),
            protocol: TunnelProtocol::OpenVpn,
            config: config.to_string(),
            dns: None,
            socks5_port: 0,
            forwards: vec![],
            instance: 0,
            username,
            password,
            otp: false,
        }
    }

    /// Хвост лога openvpn попадает в подсказку ошибки: последние непустые
    /// строки, без лога — пустая подсказка.
    #[test]
    fn openvpn_log_hint_returns_tail_and_tolerates_missing_log() {
        let tmp = tempfile::tempdir().unwrap();
        let log = tmp.path().join("openvpn.log");
        let lines: Vec<String> = (1..=12).map(|n| format!("line {n}\n")).collect();
        std::fs::write(&log, lines.concat()).unwrap();

        let hint = openvpn_log_hint(&log);
        assert!(hint.contains("line 12"), "последняя строка есть: {hint}");
        assert!(!hint.contains("line 4\n"), "обрезано до 8 строк: {hint}");
        assert!(hint.contains("line 5"), "хвост из 8 строк: {hint}");

        let missing = tmp.path().join("no-such.log");
        assert_eq!(openvpn_log_hint(&missing), "");

        let empty = tmp.path().join("empty.log");
        std::fs::write(&empty, "\n\n").unwrap();
        assert_eq!(openvpn_log_hint(&empty), "");
    }

    /// Конфиг без auth-user-pass проходит без изменений, auth-файл не пишется.
    #[test]
    fn openvpn_config_without_auth_directive_is_untouched() {
        let tmp = tempfile::tempdir().unwrap();
        let config = "remote vpn.example.com 1194\ndev tun\n";
        let args = openvpn_args(config, None);

        let out = prepare_openvpn_config(&args, tmp.path()).expect("конфиг проходит");

        assert_eq!(out, config);
        assert!(!tmp.path().join("auth.txt").exists());
    }

    /// Конфиг с auth-user-pass <файл> — на ответственности пользователя,
    /// не переписывается.
    #[test]
    fn openvpn_config_with_auth_file_is_untouched() {
        let tmp = tempfile::tempdir().unwrap();
        let config = "auth-user-pass /etc/secret/auth.txt\n";
        let args = openvpn_args(config, None);

        let out = prepare_openvpn_config(&args, tmp.path()).expect("конфиг проходит");

        assert_eq!(out, config);
        assert!(!tmp.path().join("auth.txt").exists());
    }

    /// Голый auth-user-pass + креды: директива переписана на auth.txt
    /// (0600, две строки), добавлен auth-nocache.
    #[test]
    fn bare_auth_user_pass_is_rewritten_to_auth_file() {
        let tmp = tempfile::tempdir().unwrap();
        let config = "client\nauth-user-pass\nremote vpn.example.com 443\n";
        let args = openvpn_args(config, Some(("user@corp", "s3cret")));

        let out = prepare_openvpn_config(&args, tmp.path()).expect("креды подставлены");

        let auth_path = tmp.path().join("auth.txt");
        let expected_directive = format!("auth-user-pass {}", auth_path.display());
        assert!(
            out.contains(&expected_directive),
            "директива переписана на файл: {out}"
        );
        assert!(out.contains("auth-nocache"), "auth-nocache добавлен: {out}");
        assert!(
            !out.contains("client\nauth-user-pass\n"),
            "голая директива исчезла: {out}"
        );
        assert_eq!(
            fs::read_to_string(&auth_path).unwrap(),
            "user@corp\ns3cret\n",
            "auth-файл — две строки: логин и пароль"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&auth_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "auth-файл — секрет, права 0600");
        }
    }

    /// OTP-режим передаёт логин/пароль через management и не создаёт auth.txt.
    #[test]
    fn openvpn_otp_uses_management_without_auth_file() {
        let tmp = tempfile::tempdir().unwrap();
        let config = "client\nauth-user-pass\nmanagement 127.0.0.1 7505\n\
                      management-query-passwords\nauth-retry none\n";
        let mut args = openvpn_args(config, Some(("user@corp", "s3cret")));
        args.otp = true;

        let out = prepare_openvpn_config(&args, tmp.path()).expect("OTP-конфиг подготовлен");
        let socket = crate::openvpn::management_socket(tmp.path());
        assert!(out.contains(&format!("management {} unix", socket.display())));
        assert!(out.contains("management-query-passwords"));
        assert!(out.contains("auth-retry interact"));
        assert!(out.contains("auth-nocache"));
        assert!(!out.contains("management 127.0.0.1 7505"));
        assert!(!out.contains("auth-retry none"));
        assert!(out.contains("client\nauth-user-pass\n"));
        assert!(!tmp.path().join("auth.txt").exists());
    }

    /// Голый auth-user-pass без кредов — понятная ошибка с подсказкой,
    /// а не мгновенный exit openvpn «could not read Auth username».
    #[test]
    fn bare_auth_user_pass_without_credentials_is_clear_error() {
        let tmp = tempfile::tempdir().unwrap();
        let args = openvpn_args("auth-user-pass\n", None);

        let error = prepare_openvpn_config(&args, tmp.path()).expect_err("отказ без кредов");

        let message = error.to_string();
        assert!(
            message.contains("auth-user-pass"),
            "названа директива: {message}"
        );
        assert!(
            message.contains("bottle start office-a"),
            "подсказка запуска с кредами: {message}"
        );
        assert!(!tmp.path().join("auth.txt").exists());
    }

    #[tokio::test]
    async fn up_rejects_path_traversal_before_any_syscall() {
        let bottles = Bottles::new();
        let args = UpArgs {
            id: "../evil".to_string(),
            protocol: TunnelProtocol::WireGuard,
            config: String::new(),
            dns: None,
            socks5_port: 0,
            forwards: vec![],
            instance: 0,
            username: None,
            password: None,
            otp: false,
        };
        let reply = bottles.up(args).await;
        assert_eq!(reply.code(), err::BAD_REQUEST, "барьер id на уровне API");
        assert!(
            bottles.status(None).is_empty(),
            "неудавшийся up не оставляет бутылок"
        );
    }

    #[tokio::test]
    async fn up_rejects_non_ascii_id() {
        let bottles = Bottles::new();
        let args = UpArgs {
            id: "офис".to_string(),
            protocol: TunnelProtocol::WireGuard,
            config: String::new(),
            dns: None,
            socks5_port: 0,
            forwards: vec![],
            instance: 0,
            username: None,
            password: None,
            otp: false,
        };
        let reply = bottles.up(args).await;
        assert_eq!(reply.code(), err::BAD_REQUEST);
    }

    /// TOCTOU реестра (рулинг M3-бэклога): провижининг длится десятки
    /// секунд; параллельный `up` того же id может пройти барьер
    /// `contains_key` и выиграть. Проигравший после своего туннеля
    /// обязан УВИДЕТЬ чужую запись, разобрать своё и ответить
    /// BadInstance — не перезаписать бутылку победителя.
    #[test]
    fn commit_to_registry_refuses_when_parallel_up_won() {
        let bottles = Bottles::new();
        // Победитель: успел вставить свою бутылку (instance 7).
        lock(&bottles.inner).insert(
            "office-a".to_string(),
            LiveBottle {
                handle: dummy_handle("office-a"),
                instance: 7,
            },
        );

        // Проигравший завершил провижининг своего экземпляра (instance 9).
        let outcome = bottles.commit_to_registry(dummy_handle("office-a"), "office-a", 9);

        assert!(
            matches!(&outcome, Err(AgentError::BadInstance { id }) if id == "office-a"),
            "проигравший — BadInstance, получено {outcome:?}"
        );
        // Реестр не тронут: бутылка победителя на месте, одна штука.
        let inner = lock(&bottles.inner);
        assert_eq!(inner.len(), 1);
        assert_eq!(inner["office-a"].instance, 7, "победитель не перезаписан");
    }

    /// Мирный путь: реестр пуст — вставка проходит.
    #[test]
    fn commit_to_registry_inserts_when_free() {
        let bottles = Bottles::new();

        let outcome = bottles.commit_to_registry(dummy_handle("office-a"), "office-a", 3);

        assert!(outcome.is_ok());
        let inner = lock(&bottles.inner);
        assert_eq!(inner["office-a"].instance, 3);
    }

    #[tokio::test]
    async fn down_with_foreign_instance_does_not_cancel_pending_otp_up() {
        let bottles = Bottles::new();
        let broker = Arc::new(crate::otp::OtpBroker::new("office-a"));
        let (challenge, _response) = broker.request("Код".into()).unwrap();
        let cancel = CancellationToken::new();
        let task = tokio::spawn(async { std::future::pending::<AgentReply>().await });
        lock(&bottles.otp).insert("office-a".to_string(), Arc::clone(&broker));
        bottles.pending_up.lock().await.insert(
            "office-a".to_string(),
            PendingUp {
                task,
                events: broker.subscribe(),
                cancel: cancel.clone(),
                instance: 7,
            },
        );

        let reply = bottles.down("office-a", 8).await;

        assert_eq!(reply.code(), err::STALE_INSTANCE);
        assert_eq!(broker.current(), Some(challenge));
        assert!(!cancel.is_cancelled());
        assert!(bottles.pending_up.lock().await.contains_key("office-a"));

        let session = bottles.pending_up.lock().await.remove("office-a").unwrap();
        session.task.abort();
    }

    #[tokio::test]
    async fn cancel_running_otp_tears_down_bottle_instead_of_only_adapter() {
        let bottles = Arc::new(Bottles::new());
        bottles.insert_for_test("office-a", 7);
        let broker = Arc::new(crate::otp::OtpBroker::new("office-a"));
        let (challenge, response) = broker.request("Повторный код".into()).unwrap();
        lock(&bottles.otp).insert("office-a".to_string(), broker);

        let _reply = bottles.cancel_otp("office-a", challenge.request_id).await;

        assert!(response.await.unwrap().is_none());
        assert!(bottles.status(Some("office-a")).is_empty());
        assert!(!lock(&bottles.otp).contains_key("office-a"));
    }

    #[tokio::test]
    async fn down_unknown_id_is_not_found() {
        let bottles = Bottles::new();
        let reply = bottles.down("ghost", 0).await;
        assert_eq!(reply.code(), err::NOT_FOUND);
    }

    #[tokio::test]
    async fn down_with_foreign_instance_is_stale_and_bottle_stays_alive() {
        let bottles = Bottles::new();
        bottles.insert_for_test("office-a", 7);

        let reply = bottles.down("office-a", 8).await;
        assert_eq!(
            reply.code(),
            err::STALE_INSTANCE,
            "чужое поколение — код STALE_INSTANCE"
        );

        // Бутылка жива: реестр не тронут (любое чужое поколение — ниже
        // или выше сохранённого — одинаково отвергается).
        for foreign in [0u64, 6, 8, u64::MAX] {
            let reply = bottles.down("office-a", foreign).await;
            assert_eq!(reply.code(), err::STALE_INSTANCE, "instance {foreign}");
        }
        assert_eq!(
            bottles.status(Some("office-a")),
            vec![BottleStatusInfo {
                id: "office-a".to_string(),
                state: "up".to_string(),
                detail: None,
            }],
            "бутылка чужого поколения не опускается"
        );
    }

    #[tokio::test]
    async fn down_with_own_instance_removes_bottle_from_registry() {
        let bottles = Bottles::new();
        bottles.insert_for_test("office-a", 7);

        // Свой instance — бутылка разбирается. Teardown выполняет
        // системные команды (ip netns del и др.), которые без root
        // завершаются ошибкой — значим факт удаления из реестра,
        // а не код ответа.
        let _reply = bottles.down("office-a", 7).await;
        assert!(
            bottles.status(Some("office-a")).is_empty(),
            "бутылка своего поколения удалена из реестра"
        );
    }

    #[test]
    fn status_of_empty_registry_is_empty() {
        let bottles = Bottles::new();
        assert_eq!(bottles.status(None), vec![]);
        assert_eq!(bottles.status(Some("any")), vec![]);
    }

    #[test]
    fn status_reports_exited_tunnel_as_down() {
        let bottles = Bottles::new();
        let mut handle = dummy_handle("office-a");
        #[cfg(windows)]
        let mut tunnel = Command::new("cmd")
            .args(["/d", "/c", "exit 0"])
            .spawn()
            .unwrap();
        #[cfg(not(windows))]
        let mut tunnel = Command::new("sh").args(["-c", "exit 0"]).spawn().unwrap();
        tunnel.wait().unwrap();
        handle.tunnel_child = Some(tunnel);
        lock(&bottles.inner).insert(
            "office-a".to_string(),
            LiveBottle {
                handle,
                instance: 7,
            },
        );

        let status = bottles.status(Some("office-a"));
        assert_eq!(status.len(), 1);
        assert_eq!(status[0].state, "down");
        assert_eq!(
            status[0].detail.as_deref(),
            Some("процесс туннеля завершился")
        );
    }

    #[test]
    fn status_reports_missing_veth_as_down_even_with_live_tunnel() {
        let bottles = Bottles::new();
        let mut handle = dummy_handle("office-a");
        #[cfg(windows)]
        let tunnel = Command::new("cmd")
            .args(["/d", "/c", "ping -n 30 127.0.0.1 >nul"])
            .spawn()
            .unwrap();
        #[cfg(not(windows))]
        let tunnel = Command::new("sleep").arg("30").spawn().unwrap();
        handle.tunnel_child = Some(tunnel);
        lock(&bottles.inner).insert(
            "office-a".to_string(),
            LiveBottle {
                handle,
                instance: 7,
            },
        );

        let status = bottles.status(Some("office-a"));
        let mut inner = lock(&bottles.inner);
        let live = inner.get_mut("office-a").unwrap();
        let tunnel = live.handle.tunnel_child.as_mut().unwrap();
        tunnel.kill().unwrap();
        tunnel.wait().unwrap();
        drop(inner);

        assert_eq!(status.len(), 1);
        assert_eq!(status[0].state, "down");
        let detail = status[0].detail.as_deref().unwrap();
        assert!(detail.contains("сбой проверки data-plane"));
        #[cfg(not(target_os = "linux"))]
        assert!(
            detail.contains("не удалось запустить ip"),
            "без iproute2 внешняя проверка должна сообщить о недоступном ip: {detail}"
        );
        #[cfg(target_os = "linux")]
        assert!(
            detail.contains("ip link show dev p1"),
            "основной appliance должен проверять свой внешний veth: {detail}"
        );
    }

    #[test]
    fn data_plane_probe_preserves_missing_host_veth_error() {
        let host_error = AgentError::CommandFailed {
            command: "ip link show dev np1".to_string(),
            stderr: "Device \"np1\" does not exist.".to_string(),
        };
        let error = probe_data_plane(
            || Err(host_error),
            || panic!("внутренняя проверка не должна запускаться после сбоя host-veth"),
        )
        .unwrap_err();

        assert_eq!(
            error.to_string(),
            "команда не удалась: ip link show dev np1: Device \"np1\" does not exist."
        );
    }

    #[test]
    fn data_plane_probe_runs_ip_inside_namespace() {
        assert_eq!(
            netns_link_show_args("ngate-bottle-vtb-arena", "nb1"),
            [
                "netns",
                "exec",
                "ngate-bottle-vtb-arena",
                "ip",
                "link",
                "show",
                "dev",
                "nb1",
            ]
        );
    }

    #[test]
    fn data_plane_probe_preserves_namespace_entry_error() {
        let inner_error = AgentError::CommandFailed {
            command: "ip netns exec ngate-bottle-vtb-arena ip link show dev nb1".to_string(),
            stderr: "mount --make-rshared / failed: Permission denied".to_string(),
        };
        let error = probe_data_plane(|| Ok(()), || Err(inner_error)).unwrap_err();

        assert_eq!(
            error.to_string(),
            "команда не удалась: ip netns exec ngate-bottle-vtb-arena ip link show dev nb1: mount --make-rshared / failed: Permission denied"
        );
    }

    #[test]
    fn run_dir_layout_follows_id() {
        assert_eq!(
            bottle_run_dir("office-a"),
            PathBuf::from("/run/bottles/office-a")
        );
    }

    #[test]
    fn boot_cleanup_survives_empty_state() {
        // На пустом состоянии (нет /run/bottles, нет bottle-* namespaces,
        // недоступны ip/iptables) очистка завершается без паники —
        // все шаги идемпотентны, ошибки отдельных команд логируются.
        boot_cleanup(NetworkScope::Main);
    }

    /// Собирает cmdline как в `/proc/<pid>/cmdline`: argv через NUL.
    fn cmdline(parts: &[&str]) -> String {
        parts.join("\0")
    }

    #[test]
    fn should_kill_pid_matches_relay_cmdline() {
        // ip netns exec execvp'ит команду без fork: ребёнок — сам бинарник
        // агента с аргументами relay (netns::spawn_relay).
        let relay = cmdline(&[
            "/usr/local/bin/bottle-agent",
            "relay",
            "--socks5-port",
            "10800",
            "--forward",
            "33389:10.20.30.15:3389",
        ]);
        assert!(
            should_kill_pid(&relay),
            "наш relay должен признаваться своим"
        );
    }

    #[test]
    fn should_kill_pid_matches_tunnel_cmdlines() {
        // Туннельные дети (wg::tunnel_up_wg, openvpn_up) — argv запуска
        // внутри namespace после execvp.
        let wg = cmdline(&["/usr/bin/wireguard-go", "wg3"]);
        assert!(
            should_kill_pid(&wg),
            "wireguard-go должен признаваться своим"
        );
        let ovpn = cmdline(&[
            "openvpn",
            "--config",
            "/run/bottles/office-a/openvpn.conf",
            "--dev",
            "tun0",
            "--dev-type",
            "tun",
        ]);
        assert!(should_kill_pid(&ovpn), "openvpn должен признаваться своим");
        for process in [
            "openconnect",
            "openfortivpn",
            "snx-rs",
            "ngateconsoleclient",
        ] {
            let tunnel = cmdline(&[process, "--config", "/run/bottles/office-a/config"]);
            assert!(
                should_kill_pid(&tunnel),
                "{process} должен признаваться своим"
            );
        }
    }

    #[test]
    fn should_kill_pid_rejects_unrelated_processes() {
        // Ядро сценария: после рестарта агента без перезагрузки VM pid
        // из старого pid-файла мог достаться чужому процессу.
        for parts in [
            &["nginx", "-g", "daemon off;"][..],
            &["python3", "server.py"][..],
            &["systemd", "--switched-root", "--system"][..],
            &["sshd", "-D", "-e"][..],
            &["kubelet", "--config=/etc/kubernetes/kubelet.yaml"][..],
        ] {
            let foreign = cmdline(parts);
            assert!(
                !should_kill_pid(&foreign),
                "чужой процесс не должен убиваться: {foreign:?}"
            );
        }
    }

    #[test]
    fn should_kill_pid_rejects_empty_cmdline() {
        // cmdline потоков ядра пуста — их нельзя трогать ни при каких
        // pid-файлах.
        assert!(!should_kill_pid(""));
    }

    #[test]
    fn read_cmdline_of_dead_pid_is_none() {
        // Несуществующий pid: на Linux нет /proc/<pid>/cmdline, вне Linux
        // нет /proc вовсе — оба случая дают None (pid не тронут).
        assert_eq!(read_cmdline(i32::MAX), None);
    }

    /// Тренажёр ответа-ошибки для ассертов на код/сообщение.
    trait ReplyCode {
        fn code(&self) -> &str;
        fn message(&self) -> &str;
    }

    impl ReplyCode for AgentReply {
        fn code(&self) -> &str {
            match self {
                AgentReply::Error { code, .. } => code,
                other => panic!("ожидалась ошибка, получено {other:?}"),
            }
        }

        fn message(&self) -> &str {
            match self {
                AgentReply::Error { message, .. } => message,
                other => panic!("ожидалась ошибка, получено {other:?}"),
            }
        }
    }
}
