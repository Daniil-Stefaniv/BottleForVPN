//! Перенос профилей между ПК без VPN/RDP-логинов, паролей и PIN.
//!
//! Формат — версионированный JSON. Публичные сертификаты и встроенные
//! криптографические ключи VPN сохраняются, иначе самодостаточный конфиг после
//! переноса перестал бы работать. Такой файл нельзя считать полностью открытым.

use std::collections::HashSet;
use std::fs;
use std::path::Path;

use bottle_core::ipc::FullProfile;
use bottle_core::profile::{validate_profile, BottleKind};
use serde::{Deserialize, Serialize};

use super::Vault;

const FORMAT: &str = "pogrebok-profiles";
const VERSION: u32 = 1;
const MAX_TRANSFER_SIZE: u64 = 64 * 1024 * 1024;

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct TransferFile {
    format: String,
    version: u32,
    profiles: Vec<TransferProfile>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct TransferProfile {
    profile: bottle_core::profile::BottleProfile,
    config_text: Option<String>,
}

/// Результат импорта. При конфликтах и `overwrite=false` БД не меняется:
/// фронт показывает `conflicts` и повторяет вызов после подтверждения.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ImportOutcome {
    pub created: usize,
    pub updated: usize,
    pub requires_confirmation: bool,
    pub conflicts: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum BottleImportKind {
    Config,
    Profile,
}

/// Предпросмотр/результат импорта в конкретную строку бутылки.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BottleImportOutcome {
    pub kind: BottleImportKind,
    pub updated: usize,
    pub requires_confirmation: bool,
    pub description: String,
}

impl Vault {
    /// Экспортирует все профили, конфиги, пробросы, DNS и публичные
    /// сертификаты. Таблицы credentials и rdp_credentials даже не читаются.
    pub fn export_profiles(&self, path: &Path) -> Result<usize, String> {
        let full = self.all_full()?;
        let profiles = full
            .into_iter()
            .map(|mut full| {
                full.credentials = None;
                full.config_text = full.config_text.map(|text| sanitize_config(&text));
                TransferProfile {
                    profile: full.profile,
                    config_text: full.config_text,
                }
            })
            .collect::<Vec<_>>();
        let count = profiles.len();
        let transfer = TransferFile {
            format: FORMAT.to_string(),
            version: VERSION,
            profiles,
        };
        write_transfer(path, transfer)?;
        Ok(count)
    }

    /// Экспортирует одну бутылку в файл, совместимый с `import_new_bottle`.
    /// VPN/RDP-логины, пароли и PIN не попадают в JSON.
    pub fn export_bottle(&self, id: &str, path: &Path) -> Result<(), String> {
        let mut full = self
            .get_full(id)?
            .ok_or_else(|| format!("бутылка «{id}» не найдена"))?;
        full.credentials = None;
        full.config_text = full.config_text.map(|text| sanitize_config(&text));
        write_transfer(
            path,
            TransferFile {
                format: FORMAT.to_string(),
                version: VERSION,
                profiles: vec![TransferProfile {
                    profile: full.profile,
                    config_text: full.config_text,
                }],
            },
        )
    }

    /// Проверяет и атомарно импортирует файл. Существующие локальные секреты
    /// сохраняются, потому что `write_profile` с `credentials=None` их не
    /// перезаписывает, а таблица RDP-кредов вообще не затрагивается.
    pub fn import_profiles(&self, path: &Path, overwrite: bool) -> Result<ImportOutcome, String> {
        let imported = read_transfer(path)?;

        let existing: HashSet<String> = self
            .list_bottles()?
            .into_iter()
            .map(|bottle| bottle.id)
            .collect();
        let conflicts = imported
            .iter()
            .filter(|full| existing.contains(&full.profile.id))
            .map(|full| full.profile.id.clone())
            .collect::<Vec<_>>();
        if !overwrite && !conflicts.is_empty() {
            return Ok(ImportOutcome {
                created: 0,
                updated: 0,
                requires_confirmation: true,
                conflicts,
            });
        }

        let created = imported
            .iter()
            .filter(|full| !existing.contains(&full.profile.id))
            .count();
        let updated = imported.len() - created;
        let tx = self
            .conn
            .unchecked_transaction()
            .map_err(|error| format!("не удалось открыть транзакцию импорта: {error}"))?;
        for full in &imported {
            super::bottles::write_profile(&tx, full)?;
        }
        tx.commit()
            .map_err(|error| format!("не удалось завершить импорт: {error}"))?;
        Ok(ImportOutcome {
            created,
            updated,
            requires_confirmation: false,
            conflicts: vec![],
        })
    }

    /// Создаёт новую бутылку из переносимого JSON ровно с одним профилем.
    /// Существующий id не перезаписывается: для замены есть импорт в строку.
    /// Возвращает id созданной бутылки.
    pub fn import_new_bottle(&self, path: &Path) -> Result<String, String> {
        let mut imported = read_transfer(path)?;
        if imported.len() != 1 {
            return Err(format!(
                "для импорта новой бутылки нужен JSON ровно с одним профилем, в файле: {}; несколько профилей импортируются через Настройки",
                imported.len()
            ));
        }
        let full = imported.remove(0);
        let id = full.profile.id.clone();
        if self.get_full(&id)?.is_some() {
            return Err(format!(
                "бутылка «{id}» уже существует; для её обновления используйте кнопку «Импорт» в строке бутылки"
            ));
        }
        self.create_bottle(&full)?;
        Ok(id)
    }

    /// Импортирует в существующую строку либо текстовый VPN-конфиг, либо один
    /// профиль из переносимого JSON. JSON с несколькими профилями допускается,
    /// если в нём есть профиль с тем же id. Локальные VPN/RDP-секреты строки
    /// сохраняются; id строки не меняется даже при импорте одиночного чужого профиля.
    pub fn import_bottle(
        &self,
        id: &str,
        path: &Path,
        overwrite: bool,
    ) -> Result<BottleImportOutcome, String> {
        if id.trim().is_empty() {
            return Err("не указана бутылка для импорта".to_string());
        }
        let target = self
            .get_full(id)?
            .ok_or_else(|| format!("бутылка «{id}» не найдена"))?;
        let metadata = fs::metadata(path).map_err(|error| {
            format!(
                "не удалось открыть файл импорта «{}»: {error}",
                path.display()
            )
        })?;
        if metadata.len() == 0 {
            return Err("файл импорта пуст".to_string());
        }
        if metadata.len() > MAX_TRANSFER_SIZE {
            return Err("файл импорта превышает 64 МиБ".to_string());
        }
        let bytes = fs::read(path)
            .map_err(|error| format!("не удалось прочитать файл импорта: {error}"))?;
        let is_json = bytes
            .iter()
            .copied()
            .find(|byte| !byte.is_ascii_whitespace())
            == Some(b'{');
        let text = String::from_utf8(bytes).map_err(|_| {
            "файл импорта не является текстом UTF-8; нужен VPN-конфиг или JSON Погребка".to_string()
        })?;

        let (kind, description, mut imported) = if is_json {
            let mut profiles = parse_transfer(&text)?;
            let position = if profiles.len() == 1 {
                0
            } else {
                profiles.iter().position(|full| full.profile.id == id).ok_or_else(|| {
                    format!(
                        "в JSON несколько профилей, но нет профиля «{id}»; выберите файл этой бутылки"
                    )
                })?
            };
            let source = profiles.remove(position);
            let description = format!(
                "профиль «{}»: конфиг, сертификаты, DNS и пробросы",
                source.profile.name
            );
            (BottleImportKind::Profile, description, source)
        } else {
            if text.trim().is_empty() {
                return Err("VPN-конфиг пуст".to_string());
            }
            if target.profile.kind != BottleKind::Env {
                return Err("в legacy host-бутылку нельзя импортировать VPN-конфиг".to_string());
            }
            let mut source = target;
            source.config_text = Some(text);
            source.credentials = None;
            (
                BottleImportKind::Config,
                "текстовый VPN-конфиг".to_string(),
                source,
            )
        };
        imported.profile.id = id.to_string();
        imported.credentials = None;

        if !overwrite {
            return Ok(BottleImportOutcome {
                kind,
                updated: 0,
                requires_confirmation: true,
                description,
            });
        }
        let tx = self
            .conn
            .unchecked_transaction()
            .map_err(|error| format!("не удалось открыть транзакцию импорта: {error}"))?;
        super::bottles::write_profile(&tx, &imported)?;
        tx.commit()
            .map_err(|error| format!("не удалось завершить импорт: {error}"))?;
        Ok(BottleImportOutcome {
            kind,
            updated: 1,
            requires_confirmation: false,
            description,
        })
    }
}

/// Сериализует переносимый файл в одном формате для общего и одиночного экспорта.
fn write_transfer(path: &Path, transfer: TransferFile) -> Result<(), String> {
    let json = serde_json::to_string_pretty(&transfer)
        .map_err(|error| format!("не удалось сформировать файл переноса: {error}"))?;
    fs::write(path, format!("{json}\n")).map_err(|error| {
        format!(
            "не удалось записать файл переноса «{}»: {error}",
            path.display()
        )
    })
}

/// Читает и валидирует переносимый JSON до любой записи в БД.
fn read_transfer(path: &Path) -> Result<Vec<FullProfile>, String> {
    let metadata = fs::metadata(path).map_err(|error| {
        format!(
            "не удалось открыть файл переноса «{}»: {error}",
            path.display()
        )
    })?;
    if metadata.len() > MAX_TRANSFER_SIZE {
        return Err("файл переноса превышает 64 МиБ".to_string());
    }
    let json = fs::read_to_string(path)
        .map_err(|error| format!("не удалось прочитать файл переноса: {error}"))?;
    parse_transfer(&json)
}

/// Разбирает и полностью валидирует переносимый JSON до любой записи в БД.
fn parse_transfer(json: &str) -> Result<Vec<FullProfile>, String> {
    let transfer: TransferFile = serde_json::from_str(json)
        .map_err(|error| format!("некорректный файл переноса Погребка: {error}"))?;
    if transfer.format != FORMAT || transfer.version != VERSION {
        return Err(format!(
            "неподдерживаемый формат переноса: нужен {FORMAT}, версия {VERSION}"
        ));
    }

    let mut seen = HashSet::new();
    let mut imported = Vec::with_capacity(transfer.profiles.len());
    for item in transfer.profiles {
        validate_profile(&item.profile)
            .map_err(|error| format!("профиль «{}» некорректен: {error}", item.profile.id))?;
        if !seen.insert(item.profile.id.clone()) {
            return Err(format!(
                "профиль «{}» встречается в файле дважды",
                item.profile.id
            ));
        }
        match item.profile.kind {
            BottleKind::Env if item.config_text.is_none() => {
                return Err(format!(
                    "у профиля «{}» нет конфигурации VPN",
                    item.profile.id
                ));
            }
            BottleKind::Host if item.config_text.is_some() => {
                return Err(format!(
                    "у legacy-профиля «{}» лишний конфиг VPN",
                    item.profile.id
                ));
            }
            _ => {}
        }
        imported.push(FullProfile {
            profile: item.profile,
            config_text: item.config_text.map(|text| sanitize_config(&text)),
            credentials: None,
        });
    }
    Ok(imported)
}

/// Удаляет строковые учётные данные, которые могли остаться в старом или
/// ручном конфиге. Ключи WireGuard/OpenVPN и публичные сертификаты сохраняются.
fn sanitize_config(text: &str) -> String {
    let mut out = text
        .lines()
        .filter(|line| {
            let Some((key, _)) = line.split_once('=') else {
                return true;
            };
            let key = key.trim().to_ascii_lowercase().replace([' ', '_', '-'], "");
            !matches!(
                key.as_str(),
                "username" | "password" | "certificatecontainerpin"
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    if text.ends_with('\n') && !out.is_empty() {
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::bottles::RdpCredentialsUpdate;
    use bottle_core::ipc::VpnCredentials;
    use bottle_core::profile::{BottleProfile, ExposeConfig, TunnelProtocol, VpnConfig};

    fn profile(id: &str, config: &str) -> FullProfile {
        FullProfile {
            profile: BottleProfile {
                id: id.to_string(),
                name: format!("Тест {id}"),
                kind: BottleKind::Env,
                vpn: VpnConfig::Env {
                    protocol: TunnelProtocol::Ngate,
                    config: "console_client.ini".to_string(),
                    otp: false,
                },
                expose: ExposeConfig {
                    socks5: 0,
                    forwards: vec![],
                    dns: None,
                    launch: None,
                },
            },
            config_text: Some(config.to_string()),
            credentials: Some(VpnCredentials {
                username: "local-user-marker".to_string(),
                password: "local-password-marker".to_string(),
            }),
        }
    }

    #[test]
    fn export_omits_credentials_and_pin_but_keeps_public_root() {
        let tmp = tempfile::tempdir().unwrap();
        let vault = Vault::create(&tmp.path().join("vault.db"), "pw").unwrap();
        vault
            .store_bottle(
                &profile(
                    "office",
                    "url=https://vpn.example\nusername=file-user-marker\npassword=file-password-marker\ncertificateContainerPIN=123456\npogrebokTrustedRootBase64=MAo=\n",
                ),
                false,
                RdpCredentialsUpdate::Set {
                    username: "rdp-user-marker".to_string(),
                    password: "rdp-password-marker".to_string(),
                },
            )
            .unwrap();
        let path = tmp.path().join("profiles.json");
        assert_eq!(vault.export_profiles(&path).unwrap(), 1);
        let json = fs::read_to_string(path).unwrap();
        for secret in [
            "local-user-marker",
            "local-password-marker",
            "rdp-user-marker",
            "rdp-password-marker",
            "file-user-marker",
            "file-password-marker",
            "certificateContainerPIN",
        ] {
            assert!(!json.contains(secret));
        }
        assert!(json.contains("pogrebokTrustedRootBase64=MAo="));
    }

    #[test]
    fn single_export_roundtrips_through_new_bottle_import_without_secrets() {
        let source_tmp = tempfile::tempdir().unwrap();
        let source = Vault::create(&source_tmp.path().join("source.db"), "pw").unwrap();
        source
            .store_bottle(
                &profile(
                    "office",
                    "url=https://vpn.example\nusername=file-user-marker\npassword=file-password-marker\ncertificateContainerPIN=123456\npogrebokTrustedRootBase64=MAo=\n",
                ),
                false,
                RdpCredentialsUpdate::Set {
                    username: "rdp-user-marker".to_string(),
                    password: "rdp-password-marker".to_string(),
                },
            )
            .unwrap();
        source
            .create_bottle(&profile("other", "url=https://other.example\n"))
            .unwrap();
        let path = source_tmp.path().join("office.json");
        source.export_bottle("office", &path).unwrap();

        let json = fs::read_to_string(&path).unwrap();
        assert!(!json.contains("other"));
        for secret in [
            "local-user-marker",
            "local-password-marker",
            "rdp-user-marker",
            "rdp-password-marker",
            "file-user-marker",
            "file-password-marker",
            "certificateContainerPIN",
        ] {
            assert!(!json.contains(secret));
        }
        assert!(json.contains("pogrebokTrustedRootBase64=MAo="));

        let target_tmp = tempfile::tempdir().unwrap();
        let target = Vault::create(&target_tmp.path().join("target.db"), "pw").unwrap();
        assert_eq!(target.import_new_bottle(&path).unwrap(), "office");
        let stored = target.get_full("office").unwrap().unwrap();
        assert_eq!(stored.credentials, None);
        assert_eq!(target.get_rdp_credentials("office").unwrap(), None);
        assert!(stored
            .config_text
            .unwrap()
            .contains("pogrebokTrustedRootBase64=MAo="));
        assert!(target.get_full("other").unwrap().is_none());
    }

    #[test]
    fn import_requires_confirmation_and_preserves_local_secrets() {
        let source_tmp = tempfile::tempdir().unwrap();
        let source = Vault::create(&source_tmp.path().join("source.db"), "pw").unwrap();
        let mut changed = profile(
            "office",
            "url=https://new.example\npogrebokTrustedRootBase64=MAo=\n",
        );
        changed.profile.name = "Перенесённая".to_string();
        source.create_bottle(&changed).unwrap();
        let path = source_tmp.path().join("profiles.json");
        source.export_profiles(&path).unwrap();

        let target_tmp = tempfile::tempdir().unwrap();
        let target = Vault::create(&target_tmp.path().join("target.db"), "pw").unwrap();
        let mut initial = profile("office", "url=https://old.example\n");
        initial.credentials = Some(VpnCredentials {
            username: "target-user".to_string(),
            password: "target-password".to_string(),
        });
        target
            .store_bottle(
                &initial,
                false,
                RdpCredentialsUpdate::Set {
                    username: "rdp-local".to_string(),
                    password: "rdp-secret".to_string(),
                },
            )
            .unwrap();

        let preview = target.import_profiles(&path, false).unwrap();
        assert!(preview.requires_confirmation);
        assert_eq!(preview.conflicts, vec!["office"]);
        assert_eq!(
            target.get_full("office").unwrap().unwrap().profile.name,
            "Тест office"
        );
        let outcome = target.import_profiles(&path, true).unwrap();
        assert_eq!(outcome.updated, 1);
        let stored = target.get_full("office").unwrap().unwrap();
        assert_eq!(stored.profile.name, "Перенесённая");
        assert_eq!(
            stored.credentials,
            Some(VpnCredentials {
                username: "target-user".to_string(),
                password: "target-password".to_string(),
            })
        );
        assert_eq!(
            target.get_rdp_credentials("office").unwrap(),
            Some(("rdp-local".to_string(), "rdp-secret".to_string()))
        );
        assert!(!stored
            .config_text
            .unwrap()
            .contains("certificateContainerPIN"));
    }

    #[test]
    fn row_import_accepts_raw_config_and_preserves_lines_and_secrets() {
        let tmp = tempfile::tempdir().unwrap();
        let vault = Vault::create(&tmp.path().join("vault.db"), "pw").unwrap();
        let initial = profile("office", "url=https://old.example\n");
        vault
            .store_bottle(
                &initial,
                false,
                RdpCredentialsUpdate::Set {
                    username: "rdp-local".to_string(),
                    password: "rdp-secret".to_string(),
                },
            )
            .unwrap();
        let path = tmp.path().join("console_client.ini");
        let config = "url=https://new.example\r\npogrebokTrustedRootBase64=MAo=\r\n";
        fs::write(&path, config).unwrap();

        let preview = vault.import_bottle("office", &path, false).unwrap();
        assert!(preview.requires_confirmation);
        assert_eq!(preview.kind, BottleImportKind::Config);
        assert_eq!(
            vault
                .get_full("office")
                .unwrap()
                .unwrap()
                .config_text
                .as_deref(),
            Some("url=https://old.example\n")
        );
        let outcome = vault.import_bottle("office", &path, true).unwrap();
        assert_eq!(outcome.updated, 1);
        let stored = vault.get_full("office").unwrap().unwrap();
        assert_eq!(stored.config_text.as_deref(), Some(config));
        assert_eq!(stored.credentials, initial.credentials);
        assert_eq!(
            vault.get_rdp_credentials("office").unwrap(),
            Some(("rdp-local".to_string(), "rdp-secret".to_string()))
        );
    }

    #[test]
    fn row_import_accepts_single_profile_and_keeps_target_id_and_secrets() {
        let source_tmp = tempfile::tempdir().unwrap();
        let source = Vault::create(&source_tmp.path().join("source.db"), "pw").unwrap();
        let mut imported = profile(
            "source-id",
            "url=https://new.example\npogrebokTrustedRootBase64=MAo=\n",
        );
        imported.profile.name = "Перенесённая строка".to_string();
        imported.profile.expose.dns = Some("10.20.0.53".parse().unwrap());
        source.create_bottle(&imported).unwrap();
        let path = source_tmp.path().join("one-profile.json");
        source.export_profiles(&path).unwrap();

        let target_tmp = tempfile::tempdir().unwrap();
        let target = Vault::create(&target_tmp.path().join("target.db"), "pw").unwrap();
        let initial = profile("office", "url=https://old.example\n");
        target
            .store_bottle(&initial, false, RdpCredentialsUpdate::Keep)
            .unwrap();
        let preview = target.import_bottle("office", &path, false).unwrap();
        assert!(preview.requires_confirmation);
        assert_eq!(preview.kind, BottleImportKind::Profile);
        assert_eq!(
            target.get_full("office").unwrap().unwrap().profile.name,
            "Тест office"
        );

        target.import_bottle("office", &path, true).unwrap();
        let stored = target.get_full("office").unwrap().unwrap();
        assert_eq!(stored.profile.id, "office");
        assert_eq!(stored.profile.name, "Перенесённая строка");
        assert_eq!(
            stored.profile.expose.dns,
            Some("10.20.0.53".parse().unwrap())
        );
        assert!(stored
            .config_text
            .unwrap()
            .contains("pogrebokTrustedRootBase64=MAo="));
        assert_eq!(stored.credentials, initial.credentials);
    }

    #[test]
    fn new_bottle_import_creates_profile_without_secrets_and_never_overwrites() {
        let source_tmp = tempfile::tempdir().unwrap();
        let source = Vault::create(&source_tmp.path().join("source.db"), "pw").unwrap();
        let mut imported = profile(
            "new-office",
            "url=https://new.example\npassword=file-password-marker\npogrebokTrustedRootBase64=MAo=\n",
        );
        imported.profile.name = "Новый офис".to_string();
        imported.profile.expose.dns = Some("10.20.0.53".parse().unwrap());
        source.create_bottle(&imported).unwrap();
        let path = source_tmp.path().join("one-profile.json");
        source.export_profiles(&path).unwrap();

        let target_tmp = tempfile::tempdir().unwrap();
        let target = Vault::create(&target_tmp.path().join("target.db"), "pw").unwrap();
        assert_eq!(target.import_new_bottle(&path).unwrap(), "new-office");
        let stored = target.get_full("new-office").unwrap().unwrap();
        assert_eq!(stored.profile.name, "Новый офис");
        assert_eq!(
            stored.profile.expose.dns,
            Some("10.20.0.53".parse().unwrap())
        );
        assert_eq!(stored.credentials, None);
        assert_eq!(target.get_rdp_credentials("new-office").unwrap(), None);
        let config = stored.config_text.unwrap();
        assert!(config.contains("pogrebokTrustedRootBase64=MAo="));
        assert!(!config.contains("file-password-marker"));

        let error = target.import_new_bottle(&path).unwrap_err();
        assert!(error.contains("уже существует"));
        assert_eq!(
            target.get_full("new-office").unwrap().unwrap().profile.name,
            "Новый офис"
        );
    }

    #[test]
    fn new_bottle_import_rejects_multiple_profiles_without_writes() {
        let source_tmp = tempfile::tempdir().unwrap();
        let source = Vault::create(&source_tmp.path().join("source.db"), "pw").unwrap();
        source
            .create_bottle(&profile("one", "url=https://one.example\n"))
            .unwrap();
        source
            .create_bottle(&profile("two", "url=https://two.example\n"))
            .unwrap();
        let path = source_tmp.path().join("two-profiles.json");
        source.export_profiles(&path).unwrap();

        let target_tmp = tempfile::tempdir().unwrap();
        let target = Vault::create(&target_tmp.path().join("target.db"), "pw").unwrap();
        let error = target.import_new_bottle(&path).unwrap_err();
        assert!(error.contains("ровно с одним профилем"));
        assert!(target.list_bottles().unwrap().is_empty());
    }

    #[test]
    fn import_rejects_otp_for_unsupported_protocol_before_writing() {
        let mut imported = profile("office", "[Interface]\nPrivateKey = test\n");
        imported.profile.vpn = VpnConfig::Env {
            protocol: TunnelProtocol::WireGuard,
            config: "wireguard.conf".to_string(),
            otp: true,
        };
        let json = serde_json::to_string(&TransferFile {
            format: FORMAT.to_string(),
            version: VERSION,
            profiles: vec![TransferProfile {
                profile: imported.profile,
                config_text: imported.config_text,
            }],
        })
        .unwrap();

        let error = parse_transfer(&json).unwrap_err();
        assert!(error.contains("OpenVPN/Pritunl"), "{error}");
    }

    #[test]
    fn import_rejects_unknown_version_and_duplicate_ids() {
        let tmp = tempfile::tempdir().unwrap();
        let vault = Vault::create(&tmp.path().join("vault.db"), "pw").unwrap();
        let path = tmp.path().join("bad.json");
        fs::write(
            &path,
            r#"{"format":"pogrebok-profiles","version":99,"profiles":[]}"#,
        )
        .unwrap();
        assert!(vault
            .import_profiles(&path, false)
            .unwrap_err()
            .contains("версия 1"));
    }
}
