//! Коррелированный обмен одноразовыми кодами между Linux-клиентом и GUI.
//!
//! Брокер хранит только ожидающий вопрос и канал ответа. Сам ответ живёт в
//! `oneshot` до передачи адаптеру, не сериализуется в события и не пишется
//! на диск. Повторный challenge получает новый `request_id`.

use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};

use bottle_core::protocol::OtpCode;
use tokio::sync::{broadcast, oneshot};

/// Публичная, несекретная часть запроса дополнительного фактора.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OtpChallenge {
    /// Бутылка, которой принадлежит запрос.
    pub id: String,
    /// Уникальный в пределах жизни адаптера номер запроса.
    pub request_id: u64,
    /// Текст, переданный Linux-клиентом.
    pub prompt: String,
}

struct Pending {
    challenge: OtpChallenge,
    response: oneshot::Sender<Option<OtpCode>>,
}

/// Состояние одного адаптера: не более одного ожидающего challenge.
pub struct OtpBroker {
    bottle_id: String,
    next_id: AtomicU64,
    pending: Mutex<Option<Pending>>,
    events: broadcast::Sender<OtpChallenge>,
}

impl OtpBroker {
    pub fn new(id: &str) -> Self {
        let (events, _) = broadcast::channel(16);
        Self {
            bottle_id: id.to_string(),
            next_id: AtomicU64::new(1),
            pending: Mutex::new(None),
            events,
        }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<OtpChallenge> {
        self.events.subscribe()
    }

    /// Регистрирует фактический вопрос клиента и возвращает ожидание ответа.
    pub fn request(
        &self,
        prompt: String,
    ) -> io::Result<(OtpChallenge, oneshot::Receiver<Option<OtpCode>>)> {
        let mut pending = lock(&self.pending);
        if pending.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "предыдущий запрос одноразового кода ещё не завершён",
            ));
        }
        let challenge = OtpChallenge {
            id: self.bottle_id.clone(),
            request_id: self.next_id.fetch_add(1, Ordering::Relaxed),
            prompt,
        };
        let (tx, rx) = oneshot::channel();
        *pending = Some(Pending {
            challenge: challenge.clone(),
            response: tx,
        });
        // Отсутствие подписчика не мешает: PollOtp прочитает current().
        let _ = self.events.send(challenge.clone());
        Ok((challenge, rx))
    }

    pub fn current(&self) -> Option<OtpChallenge> {
        lock(&self.pending)
            .as_ref()
            .map(|pending| pending.challenge.clone())
    }

    /// Передаёт ответ только владельцу совпадающего request_id.
    pub fn submit(&self, request_id: u64, code: OtpCode) -> Result<(), String> {
        validate_otp(code.expose())?;
        let pending = self.take(request_id)?;
        let _ = pending.response.send(Some(code));
        Ok(())
    }

    /// Отмена будит адаптер; запуск сможет пройти обычный teardown-путь.
    pub fn cancel(&self, request_id: u64) -> Result<(), String> {
        let pending = self.take(request_id)?;
        let _ = pending.response.send(None);
        Ok(())
    }

    fn take(&self, request_id: u64) -> Result<Pending, String> {
        let mut guard = lock(&self.pending);
        if guard.as_ref().map(|p| p.challenge.request_id) != Some(request_id) {
            return Err("запрос одноразового кода уже закрыт или заменён новым".to_string());
        }
        Ok(guard.take().expect("совпадающий request_id проверен"))
    }
}

/// Общая проверка без ограничения всех протоколов шестью цифрами.
pub fn validate_otp(code: &str) -> Result<(), String> {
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

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn correlated_response_reaches_only_its_challenge() {
        let broker = OtpBroker::new("office");
        let mut events = broker.subscribe();
        let (first, response) = broker.request("Введите код".into()).unwrap();
        assert_eq!(events.recv().await.unwrap(), first);
        assert!(broker
            .submit(first.request_id + 1, OtpCode::new("123456".into()))
            .is_err());
        broker
            .submit(first.request_id, OtpCode::new("123456".into()))
            .unwrap();
        assert_eq!(response.await.unwrap().unwrap().expose(), "123456");
        assert_eq!(broker.current(), None);

        let (second, _) = broker.request("Повторите код".into()).unwrap();
        assert_ne!(first.request_id, second.request_id);
    }

    #[tokio::test]
    async fn cancellation_does_not_invent_a_code() {
        let broker = OtpBroker::new("office");
        let (challenge, response) = broker.request("Код".into()).unwrap();
        broker.cancel(challenge.request_id).unwrap();
        assert!(response.await.unwrap().is_none());
    }

    #[test]
    fn validation_is_not_limited_to_six_digits_and_rejects_multiline() {
        assert!(validate_otp("123456").is_ok());
        assert!(validate_otp("response-with-text").is_ok());
        for invalid in ["", "   ", "123\n456", "123\0", &"x".repeat(257)] {
            assert!(validate_otp(invalid).is_err());
        }
    }

    #[test]
    fn otp_debug_does_not_expose_value() {
        let code = OtpCode::new("secret-response".into());
        assert_eq!(format!("{code:?}"), "<скрыт>");
    }
}
