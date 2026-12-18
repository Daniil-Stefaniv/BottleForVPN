// Кнопки решения типовых проблем: сопоставление текстов ошибок и
// событий демона с действиями, которые устраняют причину прямо из
// GUI — без ручных команд в терминале («удалите дистрибуцию
// (wsl --unregister)» превращается в кнопку «Сбросить аплаенс»).
//
// Модуль чистый и тестируемый: только распознавание. Исполнение
// действий живёт в app.ts (executeRemedy); тост и консоль
// Диагностики лишь показывают кнопки.

import type { EventWire } from "./ipc";

/** Идентификаторы решений — по ним app.ts выбирает обработчик. */
export type RemedyId =
  | "creds"
  | "appliance-reset"
  | "appliance-upgrade"
  | "daemon-start";

/** Кнопка решения: подпись, подсказка (title) и контекст бутылки. */
export interface Remedy {
  id: RemedyId;
  label: string;
  hint: string;
  /** Для решений уровня бутылки (креды). */
  bottleId?: string;
}

interface Rule {
  pattern: RegExp;
  /** null — правило неприменимо в этом контексте (нет id бутылки). */
  make: (bottleId?: string) => Remedy | null;
}

// Порядок важен: специфичные причины идут первыми; дубликаты по id
// отсекаются («аплаенс недоступен: токен утерян» — одна кнопка).
const RULES: Rule[] = [
  {
    // DaemonError::ApplianceTokenLost (crates/daemon/src/error.rs):
    // запасной путь после неудачного автоматического восстановления;
    // потерянные файлы токена сами по себе уже не требуют сброса.
    pattern: /токен утерян/i,
    make: () => ({
      id: "appliance-reset",
      label: "Сбросить аплаенс",
      hint: "Переустановить повреждённый appliance и выдать новый токен; обычное восстановление выполняется автоматически",
    }),
  },
  {
    // DaemonError::ApplianceIncompatible: «Апплайенс несовместим —
    // выполните обновление (pogrebok upgrade)» (написание «апплайенс»
    // в error.rs отличается от «аплаенс» в manager.rs — матч по
    // «несовместим»).
    pattern: /несовместим/i,
    make: () => ({
      id: "appliance-upgrade",
      label: "Обновить аплаенс",
      hint: "Пере-импорт аплаенса из свежего rootfs (pogrebok upgrade)",
    }),
  },
  {
    // Прочие недоступности аплаенса (агент не ответил и т.п.) — сброс.
    pattern: /апп?лаенс недоступен|агент апп?лаенса не ответил/i,
    make: () => ({
      id: "appliance-reset",
      label: "Сбросить аплаенс",
      hint: "Остановить бутылки, перезапустить WSL и переустановить аплаенс с нуля",
    }),
  },
  {
    // manager.rs: «конфиг требует auth-user-pass, а сохранённых кредов
    // нет» → «нет сохранённого логина/пароля — обновите их кнопкой
    // "Логин и пароль"». Решение — диалог кредов + повторный старт.
    pattern: /auth-user-pass|сохранённых кредов нет|нет сохранённого логина/i,
    make: (bottleId) =>
      bottleId === undefined
        ? null
        : {
            id: "creds",
            label: "Логин и пароль…",
            hint: "Сохранить логин/пароль бутылки и повторить запуск",
            bottleId,
          },
  },
  {
    // Демон не запущен (формулировки ipc.rs и backend.rs).
    pattern:
      /запущен ли pogrebok-daemon|не удалось подключиться к демону|нет соединения с демоном/i,
    make: () => ({
      id: "daemon-start",
      label: "Запустить демона",
      hint: "Запустить pogrebok-daemon и подключиться к нему",
    }),
  },
];

/**
 * Решения для текста ошибки/события. `bottleId` — бутылка, к которой
 * относится проблема (нужна решению кредов). Без совпадений — пустой
 * список: неизвестные ошибки остаются просто текстом.
 */
export function remediesForText(text: string, bottleId?: string): Remedy[] {
  const result: Remedy[] = [];
  for (const rule of RULES) {
    if (!rule.pattern.test(text)) {
      continue;
    }
    const remedy = rule.make(bottleId);
    if (remedy !== null && !result.some((known) => known.id === remedy.id)) {
      result.push(remedy);
    }
  }
  return result;
}

/**
 * Решения для события ленты консоли: текст — код + описание +
 * ctx.reason (у bottle.failed причина лежит там), бутылка — ctx.id.
 */
export function remediesForEvent(event: EventWire): Remedy[] {
  const reason =
    typeof event.ctx.reason === "string" ? event.ctx.reason : "";
  const bottleId =
    typeof event.ctx.id === "string" ? event.ctx.id : undefined;
  return remediesForText(`${event.event} ${event.desc} ${reason}`, bottleId);
}
