//! Сверка установленных appliance с rootfs текущего релиза и их
//! независимый переимпорт. GUI управляет бутылками и прогрессом, демон
//! сериализует WSL-операции и проверяет результат по каждой цели.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use bottle_core::ipc::{ApplianceInspection, ApplianceTarget, ApplianceUpdateStatus};
use bottle_core::profile::{TunnelProtocol, VpnConfig};

use crate::appliance::{
    is_distribution_installed, DistributionWsl, WslRunner, DISTRIBUTION, NGATE_DISTRIBUTION,
};
use crate::error::DaemonError;
use crate::pipe::is_active_state;
use crate::Daemon;

/// Проверяет обе цели последовательно. Отсутствующая дистрибуция остаётся
/// на отложенном первом импорте; любой сбой пробы не разрешает переимпорт.
pub async fn inspect(daemon: &Daemon) -> Result<Vec<ApplianceInspection>, String> {
    let manager = daemon
        .manager
        .as_ref()
        .ok_or_else(|| "менеджер бутылок не подключён".to_string())?;
    let wsl = daemon
        .wsl
        .as_ref()
        .ok_or_else(|| "WSL не подключён".to_string())?;
    let listing = wsl
        .run(&["-l", "-q"], None)
        .await
        .map_err(|error| format!("не удалось получить список WSL: {error}"))?;

    let mut items = Vec::new();
    for target in [ApplianceTarget::Main, ApplianceTarget::Ngate] {
        if !is_distribution_installed(&listing, distribution(target)) {
            items.push(ApplianceInspection {
                target,
                status: ApplianceUpdateStatus::NotInstalled,
                current_version: None,
                required_version: None,
                detail: None,
            });
            continue;
        }

        let required_version = match bundled_appliance_version(&rootfs_path(daemon, target)?) {
            Ok(version) => version,
            Err(detail) => {
                items.push(ApplianceInspection {
                    target,
                    status: ApplianceUpdateStatus::ProbeFailed,
                    current_version: None,
                    required_version: None,
                    detail: Some(detail),
                });
                continue;
            }
        };

        let item = match manager.probe_appliance_for(target).await {
            Ok(current_version) => {
                let status = if current_version == required_version {
                    ApplianceUpdateStatus::Compatible
                } else {
                    ApplianceUpdateStatus::Outdated
                };
                ApplianceInspection {
                    target,
                    status,
                    current_version: Some(current_version),
                    required_version: Some(required_version),
                    detail: None,
                }
            }
            Err(DaemonError::ApplianceIncompatible) => ApplianceInspection {
                target,
                status: ApplianceUpdateStatus::Incompatible,
                current_version: None,
                required_version: Some(required_version),
                detail: None,
            },
            Err(error) => ApplianceInspection {
                target,
                status: ApplianceUpdateStatus::ProbeFailed,
                current_version: None,
                required_version: Some(required_version),
                detail: Some(format!("не удалось проверить {}: {error}", title(target))),
            },
        };
        items.push(item);
    }
    Ok(items)
}

/// Обновляет ровно одну цель под общей блокировкой демона. Автоматический
/// вариант (`force=false`) никогда не разрешает глобальный `wsl --shutdown`.
pub async fn upgrade(
    daemon: &Daemon,
    target: ApplianceTarget,
    force: bool,
) -> Result<(Option<String>, String), String> {
    let _upgrade = daemon.upgrade_lock.lock().await;
    let manager = daemon
        .manager
        .as_ref()
        .ok_or_else(|| "менеджер бутылок не подключён".to_string())?;

    let live = affected_active_ids(daemon)
        .await
        .into_iter()
        .filter_map(|(id, owner)| (owner == target).then_some(id))
        .collect::<Vec<_>>();
    if !force && !live.is_empty() {
        return Err(format!(
            "остановите бутылки, использующие {}: {}",
            title(target),
            live.join(", ")
        ));
    }

    // Валидируем новый образ до остановки бутылок и unregister старой VM.
    let base_wsl = daemon
        .wsl
        .as_ref()
        .ok_or_else(|| "WSL не подключён".to_string())?;
    let rootfs = rootfs_path(daemon, target)?;
    let expected = bundled_appliance_version(&rootfs)?;

    if force && target == ApplianceTarget::Main {
        // Legacy-семантика подтверждённой кнопки полного сброса.
        let failed = manager.stop_all().await;
        if !failed.is_empty() {
            return Err(format!(
                "не удалось остановить бутылки: {} — обновление отменено",
                failed.join(", ")
            ));
        }
    } else if force {
        for id in &live {
            manager.stop(id).await.map_err(|error| {
                format!("не удалось остановить бутылку {id}: {error} — обновление отменено")
            })?;
        }
    }

    let data_root = data_root(daemon, target);
    if target == ApplianceTarget::Ngate {
        crate::paths::open_data_dir(&data_root)
            .map_err(|error| format!("не удалось подготовить данные NGate: {error}"))?;
    }
    let wsl: Arc<dyn WslRunner> = match target {
        ApplianceTarget::Main => Arc::clone(base_wsl),
        ApplianceTarget::Ngate => Arc::new(DistributionWsl::new(
            Arc::clone(base_wsl),
            NGATE_DISTRIBUTION,
        )),
    };
    let previous = manager.appliance_version_for(target).await;
    crate::appliance::upgrade_appliance_with_policy(
        wsl.as_ref(),
        &data_root,
        &rootfs,
        crate::manager::AGENT_CONNECT_TIMEOUT,
        force,
        force,
    )
    .await
    .map_err(|error| format!("обновление {} не удалось: {error}", title(target)))?;

    // Отдельная проверка после возврата из upgrade: версия и Status должны
    // отвечать именно у целевой VM, а не у последнего подключённого агента.
    let current = manager.probe_appliance_for(target).await.map_err(|error| {
        format!(
            "проверка {} после обновления не удалась: {error}",
            title(target)
        )
    })?;
    if current != expected {
        return Err(format!(
            "после обновления {} сообщил версию {current}, ожидалась {expected}",
            title(target)
        ));
    }
    if !manager.appliance_alive_for(target).await {
        return Err(format!("{} не отвечает после обновления", title(target)));
    }
    manager
        .remember_appliance_version_for(target, &current)
        .await;
    Ok((previous, current))
}

/// Активные env-бутылки и владелец их appliance. Host-бутылки пропускаются.
async fn affected_active_ids(daemon: &Daemon) -> Vec<(String, ApplianceTarget)> {
    let Some(manager) = &daemon.manager else {
        return Vec::new();
    };
    let states = manager.status().await;
    let registry = daemon.registry.read().expect("реестр профилей");
    states
        .into_iter()
        .filter(|state| is_active_state(&state.state))
        .filter_map(|state| {
            let full = registry.get(&state.id)?;
            match full.profile.vpn {
                VpnConfig::Env { protocol, .. } => Some((state.id, target_for_protocol(protocol))),
                VpnConfig::Host { .. } => None,
            }
        })
        .collect()
}

fn target_for_protocol(protocol: TunnelProtocol) -> ApplianceTarget {
    if protocol == TunnelProtocol::Ngate {
        ApplianceTarget::Ngate
    } else {
        ApplianceTarget::Main
    }
}

fn distribution(target: ApplianceTarget) -> &'static str {
    match target {
        ApplianceTarget::Main => DISTRIBUTION,
        ApplianceTarget::Ngate => NGATE_DISTRIBUTION,
    }
}

pub fn title(target: ApplianceTarget) -> &'static str {
    match target {
        ApplianceTarget::Main => "основной апплайенс",
        ApplianceTarget::Ngate => "апплайенс NGate",
    }
}

fn rootfs_path(daemon: &Daemon, target: ApplianceTarget) -> Result<PathBuf, String> {
    let main = daemon
        .rootfs
        .as_ref()
        .ok_or_else(|| "rootfs апплайенса не подключён".to_string())?;
    Ok(match target {
        ApplianceTarget::Main => main.clone(),
        ApplianceTarget::Ngate => main.with_file_name("pogrebok-ngate-rootfs.tar.gz"),
    })
}

fn data_root(daemon: &Daemon, target: ApplianceTarget) -> PathBuf {
    match target {
        ApplianceTarget::Main => daemon.data_root.clone(),
        ApplianceTarget::Ngate => daemon.data_root.join("ngate-appliance"),
    }
}

/// Читает только маленький version-файл из `.tar.gz`, не распаковывая rootfs.
fn bundled_appliance_version(path: &Path) -> Result<String, String> {
    let file = std::fs::File::open(path).map_err(|error| {
        format!(
            "поставляемый rootfs недоступен ({}): {error}",
            path.display()
        )
    })?;
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(file));
    let entries = archive
        .entries()
        .map_err(|error| format!("не удалось прочитать rootfs {}: {error}", path.display()))?;
    for entry in entries {
        let mut entry =
            entry.map_err(|error| format!("повреждён rootfs {}: {error}", path.display()))?;
        let is_version = entry
            .path()
            .ok()
            .is_some_and(|path| path.ends_with("etc/bottle-appliance-version"));
        if !is_version {
            continue;
        }
        let mut text = String::new();
        entry
            .by_ref()
            .take(256)
            .read_to_string(&mut text)
            .map_err(|error| format!("не удалось прочитать версию rootfs: {error}"))?;
        let version = text.trim();
        if version.is_empty() {
            return Err("версия в поставляемом rootfs пуста".to_string());
        }
        return Ok(version.to_string());
    }
    Err(format!(
        "в rootfs {} отсутствует etc/bottle-appliance-version",
        path.display()
    ))
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;

    #[test]
    fn reads_version_from_gzipped_rootfs_without_extracting() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("rootfs.tar.gz");
        let file = std::fs::File::create(&path).unwrap();
        let encoder = flate2::write::GzEncoder::new(file, flate2::Compression::default());
        let mut builder = tar::Builder::new(encoder);
        let data = b"1.2.3\n";
        let mut header = tar::Header::new_gnu();
        header.set_size(data.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder
            .append_data(&mut header, "./etc/bottle-appliance-version", &data[..])
            .unwrap();
        let mut encoder = builder.into_inner().unwrap();
        encoder.flush().unwrap();
        encoder.finish().unwrap();

        assert_eq!(bundled_appliance_version(&path).unwrap(), "1.2.3");
    }

    #[test]
    fn ngate_is_the_only_protocol_with_dedicated_target() {
        assert_eq!(
            target_for_protocol(TunnelProtocol::Ngate),
            ApplianceTarget::Ngate
        );
        for protocol in [
            TunnelProtocol::WireGuard,
            TunnelProtocol::OpenVpn,
            TunnelProtocol::OpenConnect,
            TunnelProtocol::Openfortivpn,
            TunnelProtocol::SnxRs,
        ] {
            assert_eq!(target_for_protocol(protocol), ApplianceTarget::Main);
        }
    }
}
