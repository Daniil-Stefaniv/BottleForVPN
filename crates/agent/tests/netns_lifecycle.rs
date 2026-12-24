//! Интеграционный тест жизненного цикла network namespace (задача 9).
//!
//! Работает только на Linux под root: создаёт настоящий namespace,
//! veth-пару и запускает relay — собранный `bottle-agent` (подменяется
//! через `BOTTLE_AGENT_RELAY_EXE`, потому что `current_exe()` здесь —
//! тестовый бинарник). Запуск:
//!
//! ```sh
//! sudo -E cargo test -p agent --test netns_lifecycle -- --ignored
//! ```

#![cfg(target_os = "linux")]

mod common;

use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, TcpStream};
use std::path::Path;
use std::process::{Command, Output};
use std::thread;
use std::time::{Duration, Instant};

use agent::netns::{netns_down, netns_up, set_dns, NetworkScope, Slot, SlotTable};
use common::remove_detached_veth;

/// Идентификатор тестовой бутылки.
const ID: &str = "t-a";
/// Порт SOCKS5-моста в default namespace.
const SOCKS5_PORT: u16 = 49200;
/// Имя namespace, ожидаемое в выводе `ip netns list`.
const NS_NAME: &str = "bottle-t-a";
/// Общий предел ожидания асинхронных событий ядра (запуск relay,
/// разрушение namespace после `ip netns del`).
const WAIT: Duration = Duration::from_secs(15);
/// Пауза между попытками.
const RETRY_DELAY: Duration = Duration::from_millis(100);

/// Полный цикл: подъём namespace с relay внутри, SOCKS5 через мост,
/// разбор, повторный подъём на том же слоте.
///
/// multi_thread обязателен: SOCKS5-проверка ниже — блокирующий std-сокет,
/// а мост — задача того же рантайма; в current-thread рантайме
/// блокирующий клиент замораживает планировщик и ответ моста не может
/// быть прочитан (проверено минимальным воспроизведением).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "нужны root и iproute2 (запускается CI-джобой agent-integration)"]
async fn netns_up_down_lifecycle() {
    assert_root();
    // Relay внутри ns — собранный bottle-agent, а не тестовый бинарник.
    install_relay_exe();
    cleanup_leftovers();

    let mut slots = SlotTable::default();
    let slot = slots.alloc().expect("свободный слот");

    // (а) namespace существует после netns_up.
    let handle = netns_up(&slot, ID, &[], SOCKS5_PORT)
        .await
        .expect("netns_up");
    let list = ip_output(&["netns", "list"]);
    assert!(
        list.contains(NS_NAME),
        "ip netns list не содержит {NS_NAME}: {list}"
    );

    // set_dns пишет resolv.conf в /etc/netns/<ns>.
    set_dns(ID, Some(IpAddr::V4(Ipv4Addr::new(10, 20, 30, 1)))).expect("set_dns");
    let resolv = std::fs::read_to_string(format!("/etc/netns/{NS_NAME}/resolv.conf"))
        .expect("resolv.conf создан");
    assert!(
        resolv.contains("nameserver 10.20.30.1"),
        "в resolv.conf нет сервера: {resolv}"
    );

    // (б) SOCKS5-согласование через мост: relay жив внутри namespace.
    negotiate_socks5_with_retry(SOCKS5_PORT);

    // (в) разбор: namespace и veth исчезают, каталог DNS удаляется.
    netns_down(handle).expect("netns_down");
    let list = ip_output(&["netns", "list"]);
    assert!(
        !list.contains(NS_NAME),
        "ip netns list всё ещё содержит {NS_NAME}: {list}"
    );
    assert!(
        !Path::new(&format!("/etc/netns/{NS_NAME}")).exists(),
        "каталог /etc/netns/{NS_NAME} не удалён"
    );
    wait_veth_gone(slot.idx);

    // Повторный подъём на том же слоте работает (идемпотентность адресов).
    let handle = netns_up(&slot, ID, &[], SOCKS5_PORT)
        .await
        .expect("повторный netns_up");
    negotiate_socks5_with_retry(SOCKS5_PORT);
    netns_down(handle).expect("повторный netns_down");
    wait_veth_gone(slot.idx);
}

/// Два независимых агента могут выдать первый слот одновременно: их ресурсы
/// не пересекаются. Повторное создание занятого main-veth обязано завершиться
/// ошибкой без удаления интерфейса живой бутылки.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "нужны root и iproute2 (запускается CI-джобой agent-integration)"]
async fn main_and_ngate_first_slots_coexist_without_veth_deletion() {
    assert_root();
    install_relay_exe();
    cleanup_scope_leftovers();

    let main_slot = Slot::new_in(NetworkScope::Main, 1);
    let ngate_slot = Slot::new_in(NetworkScope::Ngate, 1);
    let main = netns_up(&main_slot, "t-main", &[], 49201)
        .await
        .expect("main netns_up");
    let ngate = netns_up(&ngate_slot, "t-ngate", &[], 49202)
        .await
        .expect("NGate netns_up при живом main");

    negotiate_socks5_with_retry(49201);
    negotiate_socks5_with_retry(49202);
    let main_veth = ip_output(&["-details", "link", "show", "dev", "p1"]);
    assert!(
        main_veth.contains("link-netns bottle-t-main"),
        "main veth потерян после NGate up: {main_veth}"
    );

    // Регрессия: очистка перед соседним тестом не должна удалить np1,
    // даже если это имя уже занято рабочей NGate-бутылкой.
    remove_detached_veth("np1");
    let ngate_veth = ip_output(&["-details", "link", "show", "dev", "np1"]);
    assert!(
        ngate_veth.contains("link-netns ngate-bottle-t-ngate"),
        "очистка удалила живой NGate veth: {ngate_veth}"
    );

    let conflict = netns_up(&main_slot, "t-conflict", &[], 49203).await;
    assert!(
        conflict.is_err(),
        "дубликат присоединённого p1 не должен подниматься"
    );
    let main_veth_after_conflict = ip_output(&["-details", "link", "show", "dev", "p1"]);
    assert!(
        main_veth_after_conflict.contains("link-netns bottle-t-main"),
        "конфликт удалил чужой живой veth: {main_veth_after_conflict}"
    );
    negotiate_socks5_with_retry(49201);

    netns_down(ngate).expect("NGate netns_down");
    negotiate_socks5_with_retry(49201);
    netns_down(main).expect("main netns_down");
}

/// Выбирает relay для нативного или кросс-компилированного запуска.
/// Во втором случае CARGO_BIN_EXE содержит Windows-путь, поэтому Linux-путь
/// можно передать явно через BOTTLE_AGENT_TEST_EXE.
fn install_relay_exe() {
    let exe = std::env::var("BOTTLE_AGENT_TEST_EXE")
        .unwrap_or_else(|_| env!("CARGO_BIN_EXE_bottle-agent").to_string());
    std::env::set_var("BOTTLE_AGENT_RELAY_EXE", exe);
}

/// Паникует с внятным сообщением, если тест запущен не под root.
fn assert_root() {
    let uid = Command::new("id")
        .arg("-u")
        .output()
        .expect("запустить id")
        .stdout;
    assert_eq!(
        String::from_utf8_lossy(&uid).trim(),
        "0",
        "тест требует root: sudo -E cargo test -p agent --test netns_lifecycle -- --ignored"
    );
}

/// Убирает остатки прошлых прогонов: имя namespace, veth, каталог DNS.
fn cleanup_leftovers() {
    let _ = Command::new("ip").args(["netns", "del", NS_NAME]).status();
    let _ = std::fs::remove_dir_all(format!("/etc/netns/{NS_NAME}"));
    remove_stale_veths();
}

/// Убирает только ресурсы теста изоляции двух appliance.
fn cleanup_scope_leftovers() {
    for name in ["bottle-t-main", "ngate-bottle-t-ngate", "bottle-t-conflict"] {
        let _ = Command::new("ip").args(["netns", "del", name]).status();
        let _ = std::fs::remove_dir_all(format!("/etc/netns/{name}"));
    }
    for name in ["p1", "np1"] {
        remove_detached_veth(name);
    }
}

/// Сносит только отсоединённые хостовые veth первых слотов, оставшиеся
/// от аварийно завершённых соседних стендов. Живой p<idx> пропускается:
/// последующий netns_up сообщит о конфликте, не разрывая чужую бутылку.
fn remove_stale_veths() {
    for idx in 1..=4u8 {
        remove_detached_veth(&format!("p{idx}"));
    }
}

/// Возвращает stdout команды `ip`.
fn ip_output(args: &[&str]) -> String {
    let mut cmd = Command::new("ip");
    cmd.args(args);
    let output = cmd.output().expect("запустить ip");
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// Пытается пройти SOCKS5-согласование через мост до успеха или дедлайна.
///
/// Relay внутри namespace стартует асинхронно: первые соединения моста
/// могут попадать в ещё не слушающий порт.
fn negotiate_socks5_with_retry(port: u16) {
    let deadline = Instant::now() + WAIT;
    loop {
        match negotiate_socks5(port) {
            Ok(()) => return,
            Err(error) => {
                if Instant::now() >= deadline {
                    panic!(
                        "SOCKS5-согласование через мост 127.0.0.1:{port} \
                         не прошло за {:?}: {error:?}",
                        WAIT
                    );
                }
                thread::sleep(RETRY_DELAY);
            }
        }
    }
}

/// Одно SOCKS5-согласование: `\x05\x01\x00` → `\x05\x00`.
fn negotiate_socks5(port: u16) -> io::Result<()> {
    let mut stream = TcpStream::connect(("127.0.0.1", port))?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    stream.write_all(&[0x05, 0x01, 0x00])?;
    let mut method = [0u8; 2];
    stream.read_exact(&mut method)?;
    if method != [0x05, 0x00] {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("некорректный ответ согласования: {method:02x?}"),
        ));
    }
    Ok(())
}

/// Ждёт исчезновения хостового veth `p<idx>`.
///
/// Разрушение namespace после `ip netns del` происходит в ядре
/// асинхронно (RCU), поэтому отсутствие интерфейса опрашивается.
fn wait_veth_gone(idx: u8) {
    let name = format!("p{idx}");
    let deadline = Instant::now() + WAIT;
    loop {
        let Output { status, .. } = Command::new("ip")
            .args(["link", "show", &name])
            .output()
            .expect("запустить ip");
        if !status.success() {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "veth {name} не удалён за {:?} после netns_down",
            WAIT
        );
        thread::sleep(RETRY_DELAY);
    }
}
