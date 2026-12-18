//! Тонкий слой путей каталога данных демона (0.3). Дискового хранилища
//! профилей больше нет (профили живут в БД GUI и в памяти демона) —
//! на диске остаются только служебные файлы демона: `appliance-token`,
//! сеансовый `gui-token`, `generation-seed`, журналы `logs/`, каталог VM `vm/`.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// Открывает (создаёт при необходимости) каталог данных демона:
/// сам каталог и `logs/`. На unix каталог получает права 0700 — в нём
/// лежат секреты (токен аплаенса, спека §10); уже существующий каталог
/// с другими правами тоже ужесточается до 0700.
pub fn open_data_dir(root: &Path) -> io::Result<()> {
    fs::create_dir_all(root)?;
    fs::create_dir_all(logs_dir(root))?;
    set_private(root)?;
    Ok(())
}

/// Путь к файлу токена аплаенса (`<data>/appliance-token`).
pub fn appliance_token_path(root: &Path) -> PathBuf {
    root.join("appliance-token")
}

/// Файл сеансового токена GUI. Создаётся демоном до открытия канала
/// управления и удаляется при штатном завершении процесса.
pub struct GuiTokenFile {
    path: PathBuf,
}

impl GuiTokenFile {
    pub fn create(root: &Path, token: &str) -> io::Result<Self> {
        let path = root.join(bottle_core::ipc::GUI_TOKEN_FILE);
        // После аварийного завершения мог остаться старый файл. На Windows
        // rename не заменяет существующую цель, поэтому сначала убираем её:
        // канал управления ещё не открыт, окна без токена для GUI нет.
        match fs::remove_file(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        atomic_write(&path, token.as_bytes())?;
        Ok(Self { path })
    }
}

impl Drop for GuiTokenFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// Каталог журналов демона (`<data>/logs`).
pub fn logs_dir(root: &Path) -> PathBuf {
    root.join("logs")
}

/// Права 0700 на unix (в каталоге — секреты); вне unix — no-op.
#[cfg(unix)]
fn set_private(dir: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
}

/// Права 0700 на unix (в каталоге — секреты); вне unix — no-op.
#[cfg(not(unix))]
fn set_private(_dir: &Path) -> io::Result<()> {
    Ok(())
}

/// Атомарная запись: сначала временный файл рядом с целью, затем rename.
/// Существующий файл не портится при отказе на любом шаге; временный
/// файл при ошибке удаляется.
pub(crate) fn atomic_write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let tmp = path.with_file_name(format!("{file_name}.tmp"));

    let write = || -> io::Result<()> {
        let mut file = create_private_file(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        replace_file(&tmp, path)
    };
    let result = write();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

/// Перемещает подготовленный временный файл на место цели. Unix rename
/// заменяет цель атомарно; на Windows для того же поведения нужен
/// `MoveFileExW` с `MOVEFILE_REPLACE_EXISTING` (std::fs::rename цель не
/// заменяет). Это особенно важно при восстановлении устаревшего токена.
#[cfg(windows)]
fn replace_file(tmp: &Path, path: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{
        MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
    };

    let from: Vec<u16> = tmp.as_os_str().encode_wide().chain(Some(0)).collect();
    let to: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    // SAFETY: обе строки завершаются нулём и живут до возврата Win32-вызова;
    // других ссылок на перемещаемые буферы Windows не сохраняет.
    let result = unsafe {
        MoveFileExW(
            from.as_ptr(),
            to.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if result == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(not(windows))]
fn replace_file(tmp: &Path, path: &Path) -> io::Result<()> {
    fs::rename(tmp, path)
}

/// Создаёт файл с правами 0600 на unix (без окна с правами по umask);
/// на других платформах — обычное создание.
#[cfg(unix)]
fn create_private_file(path: &Path) -> io::Result<fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
}

/// Создаёт файл с правами 0600 на unix (без окна с правами по umask);
/// на других платформах — обычное создание.
#[cfg(not(unix))]
fn create_private_file(path: &Path) -> io::Result<fs::File> {
    fs::File::create(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_data_dir_creates_layout() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("data");
        open_data_dir(&root).unwrap();

        assert!(root.is_dir());
        assert!(logs_dir(&root).is_dir());
        assert_eq!(appliance_token_path(&root), root.join("appliance-token"));
    }

    #[test]
    fn gui_token_replaces_stale_file_and_is_removed_on_drop() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("data");
        open_data_dir(&root).unwrap();
        let path = root.join(bottle_core::ipc::GUI_TOKEN_FILE);
        fs::write(&path, b"stale").unwrap();
        let token = (0..64).map(|_| 'a').collect::<String>();

        let file = GuiTokenFile::create(&root, &token).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), token);
        drop(file);
        assert!(!path.exists());
    }

    #[test]
    fn atomic_write_replaces_existing_file() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("token");
        fs::write(&path, b"stale").unwrap();

        atomic_write(&path, b"recovered").unwrap();

        assert_eq!(fs::read(&path).unwrap(), b"recovered");
        assert!(!tmp.path().join("token.tmp").exists());
    }

    #[cfg(unix)]
    #[test]
    fn open_data_dir_tightens_permissions_to_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("data");
        fs::create_dir_all(&root).unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).unwrap();

        open_data_dir(&root).unwrap();

        let mode = fs::metadata(&root).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700, "каталог данных — только владелец");
    }

    #[cfg(unix)]
    #[test]
    fn atomic_write_creates_owner_only_file() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("token");
        atomic_write(&path, b"secret").unwrap();

        assert_eq!(fs::read_to_string(&path).unwrap(), "secret");
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "файл секрета — только владелец");
        assert!(
            !tmp.path().join("token.tmp").exists(),
            "временный файл убран"
        );
    }
}
