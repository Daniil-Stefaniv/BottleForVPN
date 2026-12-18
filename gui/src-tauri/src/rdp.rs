//! Запуск штатного MSTSC с отдельными RDP-кредами.
//!
//! Пароль никогда не попадает в командную строку. На Windows он временно
//! записывается через Credential Manager, а прежняя запись TERMSRV/127.0.0.1
//! сохраняется в памяти и восстанавливается после запуска. UI Automation
//! нажимает только «Подключить»/«Connect» в окнах созданного нами процесса.
//! Если сервер запрещает сохранённые учётные данные, Windows покажет штатный
//! диалог для ручного ввода пароля; Погребок в него не вмешивается.

use std::sync::atomic::{AtomicBool, Ordering};

static AUTO_LAUNCH: AtomicBool = AtomicBool::new(false);

struct LaunchGuard;

impl Drop for LaunchGuard {
    fn drop(&mut self) {
        AUTO_LAUNCH.store(false, Ordering::Release);
    }
}

#[cfg(windows)]
mod platform {
    use std::mem::ManuallyDrop;
    use std::process::Command;
    use std::ptr::null_mut;
    use std::thread;
    use std::time::{Duration, Instant};

    use windows::core::{HRESULT, PCWSTR, PWSTR};
    use windows::Win32::Foundation::ERROR_NOT_FOUND;
    use windows::Win32::Security::Credentials::{
        CredDeleteW, CredFree, CredReadW, CredWriteW, CREDENTIALW, CRED_FLAGS,
        CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC,
    };
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER,
        COINIT_APARTMENTTHREADED,
    };
    use windows::Win32::System::Variant::{VARIANT, VARIANT_0, VARIANT_0_0, VT_I4};
    use windows::Win32::UI::Accessibility::{
        CUIAutomation, IUIAutomation, IUIAutomationInvokePattern, TreeScope_Children,
        TreeScope_Descendants, UIA_ButtonControlTypeId, UIA_ControlTypePropertyId,
        UIA_InvokePatternId, UIA_ProcessIdPropertyId,
    };

    const RDP_TARGET: &str = "TERMSRV/127.0.0.1";
    const AUTOMATION_TIMEOUT: Duration = Duration::from_secs(20);
    const CREDENTIAL_HOLD_AFTER_CONNECT: Duration = Duration::from_secs(15);
    const POLL_INTERVAL: Duration = Duration::from_millis(250);

    /// Прежняя запись Credential Manager остаётся в выделенной Windows памяти,
    /// пока не закончится запуск. Её blob затирается перед CredFree.
    struct TemporaryCredential {
        target: Vec<u16>,
        previous: *mut CREDENTIALW,
    }

    // Указатель принадлежит одному объекту и используется только в потоке
    // запуска; Windows освобождает его там же через CredFree.
    unsafe impl Send for TemporaryCredential {}

    impl TemporaryCredential {
        fn install(username: &str, password: &str) -> Result<Self, String> {
            let target = wide(RDP_TARGET);
            let mut previous = null_mut();
            let previous = unsafe {
                match CredReadW(
                    PCWSTR(target.as_ptr()),
                    CRED_TYPE_GENERIC,
                    None,
                    &mut previous,
                ) {
                    Ok(()) => previous,
                    Err(error) if error.code() == HRESULT::from_win32(ERROR_NOT_FOUND.0) => {
                        null_mut()
                    }
                    Err(error) => {
                        return Err(format!(
                            "не удалось прочитать прежние учётные данные RDP: {error}"
                        ))
                    }
                }
            };

            let mut user = wide(username);
            let mut password_utf16: Vec<u16> = password.encode_utf16().collect();
            let mut blob: Vec<u8> = password_utf16
                .iter()
                .flat_map(|unit| unit.to_le_bytes())
                .collect();
            let blob_size = match u32::try_from(blob.len()) {
                Ok(size) => size,
                Err(_) => {
                    unsafe { free_previous(previous) };
                    return Err("пароль RDP слишком длинный для Windows".to_string());
                }
            };
            let credential = CREDENTIALW {
                Flags: CRED_FLAGS(0),
                Type: CRED_TYPE_GENERIC,
                TargetName: PWSTR(target.as_ptr().cast_mut()),
                CredentialBlobSize: blob_size,
                CredentialBlob: blob.as_mut_ptr(),
                Persist: CRED_PERSIST_LOCAL_MACHINE,
                UserName: PWSTR(user.as_mut_ptr()),
                ..Default::default()
            };
            let written = unsafe { CredWriteW(&credential, 0) };
            password_utf16.fill(0);
            blob.fill(0);
            if let Err(error) = written {
                unsafe { free_previous(previous) };
                return Err(format!(
                    "не удалось передать учётные данные RDP в Windows: {error}"
                ));
            }
            Ok(Self { target, previous })
        }
    }

    impl Drop for TemporaryCredential {
        fn drop(&mut self) {
            unsafe {
                if self.previous.is_null() {
                    let _ = CredDeleteW(PCWSTR(self.target.as_ptr()), CRED_TYPE_GENERIC, None);
                } else {
                    // Восстанавливаем именно прежнюю запись пользователя, а не
                    // молча удаляем её вместе с временной.
                    let _ = CredWriteW(self.previous, 0);
                    let previous = &*self.previous;
                    if !previous.CredentialBlob.is_null() {
                        previous
                            .CredentialBlob
                            .write_bytes(0, previous.CredentialBlobSize as usize);
                    }
                    CredFree(self.previous.cast());
                }
            }
        }
    }

    unsafe fn free_previous(previous: *mut CREDENTIALW) {
        if !previous.is_null() {
            let credential = &*previous;
            if !credential.CredentialBlob.is_null() {
                credential
                    .CredentialBlob
                    .write_bytes(0, credential.CredentialBlobSize as usize);
            }
            CredFree(previous.cast());
        }
    }

    fn wide(value: &str) -> Vec<u16> {
        value.encode_utf16().chain(Some(0)).collect()
    }

    pub fn launch(
        address: &str,
        credentials: Option<(String, String)>,
        launch_lock: super::LaunchGuard,
    ) -> Result<(), String> {
        let temporary = credentials
            .as_ref()
            .map(|(username, password)| TemporaryCredential::install(username, password))
            .transpose()?;
        let mut child = Command::new("mstsc.exe")
            .arg(format!("/v:{address}"))
            .spawn()
            .map_err(|e| format!("не удалось запустить RDP-клиент Windows: {e}"))?;

        if let Some(temporary) = temporary {
            thread::spawn(move || {
                // Мьютекс остаётся захваченным на весь короткий период подмены:
                // два автоподключения не могут перезаписать TERMSRV/127.0.0.1.
                let _lock = launch_lock;
                let deadline = Instant::now() + AUTOMATION_TIMEOUT;
                while Instant::now() < deadline {
                    match child.try_wait() {
                        Ok(Some(_)) => break,
                        Ok(None) => {}
                        Err(_) => break,
                    }
                    if matches!(click_connect_once(child.id()), Ok(true)) {
                        // Invoke возвращается до того, как MSTSC и Credential UI
                        // обязательно успеют прочитать временную запись.
                        thread::sleep(CREDENTIAL_HOLD_AFTER_CONNECT);
                        break;
                    }
                    thread::sleep(POLL_INTERVAL);
                }
                drop(temporary);
            });
        }
        Ok(())
    }

    struct ComGuard;

    impl Drop for ComGuard {
        fn drop(&mut self) {
            unsafe { CoUninitialize() };
        }
    }

    fn variant_i32(value: i32) -> VARIANT {
        let mut inner = VARIANT_0_0 {
            vt: VT_I4,
            ..Default::default()
        };
        inner.Anonymous.lVal = value;
        VARIANT {
            Anonymous: VARIANT_0 {
                Anonymous: ManuallyDrop::new(inner),
            },
        }
    }

    /// Одна безопасная попытка: ищет только top-level окна конкретного PID,
    /// затем кнопку внутри такого окна. SendKeys и глобальный фокус не нужны.
    fn click_connect_once(process_id: u32) -> Result<bool, String> {
        unsafe {
            CoInitializeEx(None, COINIT_APARTMENTTHREADED)
                .ok()
                .map_err(|e| format!("COM UI Automation: {e}"))?;
            let _com = ComGuard;
            let automation: IUIAutomation =
                CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)
                    .map_err(|e| format!("UI Automation: {e}"))?;
            let root = automation
                .GetRootElement()
                .map_err(|e| format!("корень UI Automation: {e}"))?;
            let process_condition = automation
                .CreatePropertyCondition(UIA_ProcessIdPropertyId, &variant_i32(process_id as i32))
                .map_err(|e| format!("фильтр окон RDP: {e}"))?;
            let windows = root
                .FindAll(TreeScope_Children, &process_condition)
                .map_err(|e| format!("поиск окон RDP: {e}"))?;
            let button_condition = automation
                .CreatePropertyCondition(
                    UIA_ControlTypePropertyId,
                    &variant_i32(UIA_ButtonControlTypeId.0),
                )
                .map_err(|e| format!("фильтр кнопок RDP: {e}"))?;

            for window_index in 0..windows.Length().unwrap_or(0) {
                let Ok(window) = windows.GetElement(window_index) else {
                    continue;
                };
                let window_name = window
                    .CurrentName()
                    .map(|name| normalize(&name.to_string()))
                    .unwrap_or_default();
                let is_security = matches!(
                    window_name.as_str(),
                    "windows security" | "безопасность windows"
                );
                let Ok(buttons) = window.FindAll(TreeScope_Descendants, &button_condition) else {
                    continue;
                };
                for button_index in 0..buttons.Length().unwrap_or(0) {
                    let Ok(button) = buttons.GetElement(button_index) else {
                        continue;
                    };
                    let Ok(name) = button.CurrentName() else {
                        continue;
                    };
                    let name = normalize(&name.to_string());
                    let is_connect = matches!(name.as_str(), "подключить" | "connect");
                    let is_security_ok = is_security && matches!(name.as_str(), "ок" | "ok");
                    if !is_connect && !is_security_ok {
                        continue;
                    }
                    if let Ok(pattern) = button
                        .GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId)
                    {
                        pattern
                            .Invoke()
                            .map_err(|e| format!("не удалось нажать кнопку RDP: {e}"))?;
                        return Ok(true);
                    }
                }
            }
            Ok(false)
        }
    }

    fn normalize(value: &str) -> String {
        value
            .trim()
            .trim_end_matches(['.', '…'])
            .replace('&', "")
            .to_lowercase()
    }

    #[cfg(test)]
    mod tests {
        use super::normalize;

        #[test]
        fn button_names_ignore_accelerators_and_trailing_dot() {
            assert_eq!(normalize(" &Connect… "), "connect");
            assert_eq!(normalize(" &Connect. "), "connect");
            assert_eq!(normalize("Подключить."), "подключить");
        }
    }
}

#[cfg(not(windows))]
mod platform {
    use std::process::Command;

    pub fn launch(
        address: &str,
        _credentials: Option<(String, String)>,
        _launch_lock: super::LaunchGuard,
    ) -> Result<(), String> {
        Command::new("mstsc.exe")
            .arg(format!("/v:{address}"))
            .spawn()
            .map(|_| ())
            .map_err(|e| format!("не удалось запустить RDP-клиент Windows: {e}"))
    }
}

pub fn launch(address: &str, credentials: Option<(String, String)>) -> Result<(), String> {
    AUTO_LAUNCH
        .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
        .map_err(|_| "другое автоматическое RDP-подключение ещё запускается".to_string())?;
    platform::launch(address, credentials, LaunchGuard)
}
