//! Разбор и запуск команд из профиля бутылки (T13).
//!
//! Поле `expose.launch` (env- и host-бутылки) и аргументы host-клиента
//! (`[vpn] args`) — это командная строка «программа и её аргументы»,
//! а не shell-скрипт: [`split_command_line`] разбивает её в argv
//! мини-shlex'ом (кавычки, экранированные пробелы), [`spawn_launch`]
//! запускает результат без посредника shell.

use bottle_core::protocol::ForwardPort;

const SOCKS5_PLACEHOLDER: &str = "{socks5}";
const FORWARD_PLACEHOLDER: &str = "{forward}";
const TARGETED_FORWARD_PREFIX: &str = "{forward:";

/// Подставляет фактические порты слушателей в команду `expose.launch`.
///
/// `{forward}` допустим только при одном пробросе; для нескольких нужен
/// `{forward:host:port}`. Незнакомые плейсхолдеры сохраняются как обычный
/// текст, поэтому существующие команды остаются обратно совместимыми.
pub(crate) fn render_launch(
    command: &str,
    socks5: Option<u16>,
    forwards: &[ForwardPort],
) -> Result<String, String> {
    let mut rendered = command.to_string();

    if rendered.contains(SOCKS5_PLACEHOLDER) {
        let port = socks5.ok_or_else(|| {
            "плейсхолдер {socks5}: фактический SOCKS5-порт ещё не назначен".to_string()
        })?;
        rendered = rendered.replace(SOCKS5_PLACEHOLDER, &port.to_string());
    }

    if rendered.contains(FORWARD_PLACEHOLDER) {
        let port = match forwards {
            [forward] => forward.port,
            [] => {
                return Err(
                    "плейсхолдер {forward}: в профиле нет ни одного TCP-проброса".to_string(),
                )
            }
            _ => {
                return Err(
                    "плейсхолдер {forward} неоднозначен при нескольких пробросах; \
                     используйте {forward:host:port}"
                        .to_string(),
                )
            }
        };
        rendered = rendered.replace(FORWARD_PLACEHOLDER, &port.to_string());
    }

    let mut cursor = 0;
    while let Some(relative_start) = rendered[cursor..].find(TARGETED_FORWARD_PREFIX) {
        let start = cursor + relative_start;
        let target_start = start + TARGETED_FORWARD_PREFIX.len();
        let Some(relative_end) = rendered[target_start..].find('}') else {
            return Err("незакрытый плейсхолдер {forward:host:port}".to_string());
        };
        let end = target_start + relative_end;
        let target = rendered[target_start..end].to_string();
        let forward = forwards
            .iter()
            .find(|forward| forward.target == target)
            .ok_or_else(|| format!("плейсхолдер {{forward:{target}}}: такой проброс не найден"))?;
        let replacement = forward.port.to_string();
        rendered.replace_range(start..=end, &replacement);
        cursor = start + replacement.len();
    }

    Ok(rendered)
}

/// Разбивает командную строку на аргументы (мини-shlex).
///
/// Поддерживает одинарные и двойные кавычки — содержимое в кавычках не
/// делится по пробелам (`"C:\Program Files\app.exe"` — один аргумент,
/// слэши пути сохраняются) — и экранирование обратным слэшем: `\ ` —
/// пробел вне кавычек, `\"`, `\\` — соответствующий символ. Перед
/// «обычными» символами слэш literal (пути Windows не требуют двойного
/// экранирования; семантика двойных кавычек POSIX). В одинарных кавычках
/// не экранируется ничего. Кавычки склеивают соседние фрагменты
/// (`a"b c"d` → один аргумент `ab cd`), пара кавычек создаёт пустой
/// аргумент. Незакрытая кавычка поглощает остаток строки (мягкое
/// поведение для рукописного поля профиля). Пустая строка и строка
/// из пробелов дают пустой список.
pub(crate) fn split_command_line(line: &str) -> Vec<String> {
    let mut parts: Vec<String> = Vec::new();
    let mut current = String::new();
    // Аргумент начат: кавычки считаются началом (`''` — осмысленный
    // пустой аргумент), голый пробел — завершением.
    let mut started = false;
    let mut chars = line.chars();

    /// Экранируемый символ: слэш перед ним теряет спецсмысл.
    fn escapable(c: char) -> bool {
        matches!(c, '"' | '\'' | '\\' | ' ' | '\t' | '\r' | '\n')
    }

    loop {
        let Some(c) = chars.next() else {
            // Строка кончилась: незавершённый аргумент уходит в parts.
            if started {
                parts.push(current);
            }
            return parts;
        };
        match c {
            ' ' | '\t' | '\r' | '\n' => {
                if started {
                    parts.push(std::mem::take(&mut current));
                    started = false;
                }
            }
            '\'' => {
                started = true;
                // Внутри одинарных кавычек ничего не экранируется (POSIX);
                // незакрытая кавычка поглощает остаток строки.
                for inner in chars.by_ref() {
                    if inner == '\'' {
                        break;
                    }
                    current.push(inner);
                }
            }
            '"' => {
                started = true;
                // В двойных кавычках экранируются только `"` и `\`
                // (семантика POSIX: слэш перед прочими символами —
                // literal, пути Windows сохраняются); незакрытая — до
                // конца строки.
                while let Some(inner) = chars.next() {
                    match inner {
                        '"' => break,
                        '\\' => match chars.next() {
                            Some(esc @ ('"' | '\\')) => current.push(esc),
                            Some(other) => {
                                current.push('\\');
                                current.push(other);
                            }
                            // Хвостовой слэш в незакрытой кавычке.
                            None => current.push('\\'),
                        },
                        other => current.push(other),
                    }
                }
            }
            '\\' => {
                started = true;
                // Вне кавычек слэш экранирует пробелы/кавычки/слэш,
                // перед прочими символами — literal (пути Windows).
                match chars.next() {
                    Some(esc) if escapable(esc) => current.push(esc),
                    Some(other) => {
                        current.push('\\');
                        current.push(other);
                    }
                    // Хвостовой слэш без пары — literal.
                    None => current.push('\\'),
                }
            }
            other => {
                started = true;
                current.push(other);
            }
        }
    }
}

/// Запускает команду `expose.launch` после перехода бутылки в `up`
/// (спека §7.1): сначала подставляет фактические порты, затем строит argv
/// из [`split_command_line`]. Вывод не ждём, ошибка подготовки или запуска —
/// только журнал (launch не является частью контракта `up`).
pub(crate) fn spawn_launch(command: &str, socks5: Option<u16>, forwards: &[ForwardPort]) {
    let command = match render_launch(command, socks5, forwards) {
        Ok(command) => command,
        Err(error) => {
            tracing::warn!(command = %command, %error, "не удалось подготовить launch");
            return;
        }
    };
    let mut argv = split_command_line(&command).into_iter();
    let Some(program) = argv.next() else {
        tracing::warn!(command = %command, "launch пуст — не запущен");
        return;
    };
    let mut process = std::process::Command::new(program);
    process.args(argv);
    // Демон может быть запущен из GUI без консоли: без этого флага
    // консольный launch-процесс показывал бы окно консоли.
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        process.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    match process.spawn() {
        Ok(child) => tracing::info!(command = %command, pid = child.id(), "launch запущен"),
        Err(error) => tracing::warn!(command = %command, %error, "не удалось запустить launch"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Векторная проверка: строка → ожидаемый argv.
    fn check(line: &str, expected: &[&str]) {
        assert_eq!(
            split_command_line(line),
            expected.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
            "строка {line:?}"
        );
    }

    fn forward(port: u16, target: &str) -> ForwardPort {
        ForwardPort {
            port,
            target: target.to_string(),
        }
    }

    #[test]
    fn render_launch_substitutes_single_forward_port() {
        let rendered = render_launch(
            "mstsc /v:127.0.0.1:{forward}",
            None,
            &[forward(59132, "10.10.20.3:54321")],
        )
        .unwrap();
        assert_eq!(rendered, "mstsc /v:127.0.0.1:59132");
    }

    #[test]
    fn render_launch_substitutes_socks5_and_targeted_forward() {
        let forwards = [
            forward(53001, "10.10.20.3:54321"),
            forward(53389, "10.20.30.15:3389"),
        ];
        let rendered = render_launch(
            "client --proxy 127.0.0.1:{socks5} --server 127.0.0.1:{forward:10.20.30.15:3389}",
            Some(53424),
            &forwards,
        )
        .unwrap();
        assert_eq!(
            rendered,
            "client --proxy 127.0.0.1:53424 --server 127.0.0.1:53389"
        );
    }

    #[test]
    fn render_launch_preserves_commands_without_known_placeholders() {
        let command = r#"app --literal "{unknown}" --value 42"#;
        let rendered = render_launch(command, None, &[]).unwrap();
        assert_eq!(rendered, command);
    }

    #[test]
    fn render_launch_rejects_ambiguous_or_missing_forward() {
        let forwards = [
            forward(53001, "10.10.20.3:54321"),
            forward(53389, "10.20.30.15:3389"),
        ];
        let ambiguous = render_launch("app {forward}", None, &forwards).unwrap_err();
        assert!(ambiguous.contains("неоднозначен"));
        let missing = render_launch("app {forward:10.99.99.99:1}", None, &forwards).unwrap_err();
        assert!(missing.contains("такой проброс не найден"));
    }

    #[test]
    fn render_launch_uses_fresh_port_after_retry() {
        let target = "10.10.20.3:54321";
        let first = render_launch(
            "mstsc /v:127.0.0.1:{forward}",
            None,
            &[forward(59132, target)],
        )
        .unwrap();
        let retried = render_launch(
            "mstsc /v:127.0.0.1:{forward}",
            None,
            &[forward(60140, target)],
        )
        .unwrap();
        assert_eq!(first, "mstsc /v:127.0.0.1:59132");
        assert_eq!(retried, "mstsc /v:127.0.0.1:60140");
    }

    #[test]
    fn plain_command_splits_on_whitespace() {
        check("mstsc /v:127.0.0.1:5", &["mstsc", "/v:127.0.0.1:5"]);
        check(
            "vpn connect office --silent",
            &["vpn", "connect", "office", "--silent"],
        );
        // Разные пробельные символы, повторные пробелы.
        check("  a \t b  ", &["a", "b"]);
    }

    #[test]
    fn empty_and_blank_lines_give_no_args() {
        check("", &[]);
        check("   ", &[]);
        check("\t \n", &[]);
    }

    #[test]
    fn double_quoted_argument_with_space_stays_single() {
        check(
            r#""C:\Program Files\Vendor\vpn.exe" connect"#,
            &[r"C:\Program Files\Vendor\vpn.exe", "connect"],
        );
        check(
            r#"copy "a b.txt" "c d.txt""#,
            &["copy", "a b.txt", "c d.txt"],
        );
        // Слэши путей Windows не требуют двойного экранирования:
        // перед «обычными» символами слэш literal (семантика POSIX).
        check(r#""a\b\c d""#, &[r"a\b\c d"]);
        check(
            r"C:\Program Files\unquoted",
            &[r"C:\Program", r"Files\unquoted"],
        );
    }

    #[test]
    fn single_quoted_argument_with_space_stays_single() {
        check(r"'/opt/my app/vpn' --flag", &["/opt/my app/vpn", "--flag"]);
        // Внутри одинарных кавычек ничего не экранируется (POSIX).
        check(r"printf 'a \ b'", &["printf", r"a \ b"]);
    }

    #[test]
    fn escaped_space_does_not_split() {
        check(r"a\ b c", &["a b", "c"]);
        check(r#""a\"b" c"#, &[r#"a"b"#, "c"]);
        check(r"a\\b", &[r"a\b"]);
        // Хвостовой слэш — literal, не теряет аргумент.
        check("dir\\", &["dir\\"]);
    }

    #[test]
    fn quotes_glue_fragments_and_empty_quotes_give_empty_arg() {
        check(r#"a"b c"d"#, &["ab cd"]);
        check("a''b", &["ab"]);
        check("cmd '' arg", &["cmd", "", "arg"]);
    }

    #[test]
    fn unclosed_quote_consumes_rest_of_line() {
        check(r#""abc def"#, &["abc def"]);
        check("'abc", &["abc"]);
    }
}
