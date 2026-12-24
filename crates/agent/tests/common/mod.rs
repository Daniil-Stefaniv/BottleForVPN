use std::process::Command;

/// Удаляет только отсоединённый хостовый veth, оставшийся после аварийного
/// теста. Интерфейс, присоединённый к namespace работающей бутылки, не трогаем:
/// имена слотов общие для тестового и рабочего агентов в одном WSL.
pub fn remove_detached_veth(name: &str) {
    let output = Command::new("ip")
        .args(["-details", "link", "show", "dev", name])
        .output()
        .expect("запустить ip");
    if !output.status.success() {
        return;
    }

    let details = String::from_utf8_lossy(&output.stdout);
    if details
        .split_whitespace()
        .any(|field| field == "link-netns")
    {
        eprintln!("не удаляю {name}: интерфейс присоединён к живому namespace");
        return;
    }

    // `link-netnsid` без `link-netns` обозначает отсоединённый остаток,
    // который можно безопасно убрать перед повторным запуском стенда.
    let _ = Command::new("ip").args(["link", "del", name]).status();
}
