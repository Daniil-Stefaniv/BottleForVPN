// Тесты матчера решений (remedies.ts): формулировки — дословно из
// демона (crates/daemon/src/error.rs, manager.rs) и моста GUI;
// неизвестные тексты решений не дают (тост остаётся просто текстом).

import { describe, expect, it } from "vitest";
import type { EventWire } from "./ipc";
import { remediesForEvent, remediesForText } from "./remedies";

describe("remediesForText", () => {
  it("«токен утерян» → «Сбросить аплаенс» (ApplianceTokenLost)", () => {
    const remedies = remediesForText(
      "аплаенс недоступен: токен утерян — удалите дистрибуцию pogrebok (wsl --unregister) и повторите",
    );
    expect(remedies).toHaveLength(1);
    expect(remedies[0]?.id).toBe("appliance-reset");
    expect(remedies[0]?.label).toBe("Сбросить аплаенс");
  });

  it("«Апплайенс несовместим» → «Обновить аплаенс»", () => {
    const remedies = remediesForText(
      "аплаенс недоступен: Апплайенс несовместим — выполните обновление (pogrebok upgrade)",
    );
    expect(remedies.map((remedy) => remedy.id)).toEqual([
      "appliance-upgrade",
      "appliance-reset",
    ]);
  });

  it("«агент аплаенса не ответил» → «Сбросить аплаенс»", () => {
    const remedies = remediesForText(
      "агент аплаенса не ответил за 30s: тайм-аут",
    );
    expect(remedies.map((remedy) => remedy.id)).toEqual(["appliance-reset"]);
  });

  it("«нет сохранённого логина/пароля» + id → «Логин и пароль…»", () => {
    const remedies = remediesForText(
      "бутылка «iff»: нет сохранённого логина/пароля — обновите их кнопкой «Логин и пароль»",
      "iff",
    );
    expect(remedies).toHaveLength(1);
    expect(remedies[0]?.id).toBe("creds");
    expect(remedies[0]?.bottleId).toBe("iff");
  });

  it("auth-user-pass из события демона тоже распознаётся", () => {
    const remedies = remediesForText(
      "конфиг требует auth-user-pass, а сохранённых кредов нет",
      "iff",
    );
    expect(remedies[0]?.id).toBe("creds");
  });

  it("креды без id бутылки решения не дают", () => {
    expect(
      remediesForText("конфиг требует auth-user-pass, а сохранённых кредов нет"),
    ).toEqual([]);
  });

  it("демон не запущен → «Запустить демона»", () => {
    for (const text of [
      "не удалось подключиться к демону — запущен ли pogrebok-daemon?",
      "нет соединения с демоном",
    ]) {
      const remedies = remediesForText(text);
      expect(remedies.map((remedy) => remedy.id)).toEqual(["daemon-start"]);
    }
  });

  it("неизвестная ошибка — без кнопок", () => {
    expect(remediesForText("бутылка занята: идёт проброс портов")).toEqual([]);
    expect(remediesForText("хранилище не разблокировано")).toEqual([]);
  });
});

describe("remediesForEvent", () => {
  const base: EventWire = {
    ts: "2026-12-02T07:10:58Z",
    level: "warn",
    src: "daemon",
    event: "bottle.failed",
    desc: "поднятие бутылки не удалось",
    ctx: {},
  };

  it("причина из ctx.reason участвует в матче, id — в решении кредов", () => {
    const tokenLost = remediesForEvent({
      ...base,
      ctx: {
        id: "iff",
        reason:
          "аплаенс недоступен: токен утерян — удалите дистрибуцию pogrebok (wsl --unregister) и повторите",
      },
    });
    expect(tokenLost.map((remedy) => remedy.id)).toEqual(["appliance-reset"]);

    const creds = remediesForEvent({
      ...base,
      level: "info",
      desc: "конфиг требует auth-user-pass, а сохранённых кредов нет",
      ctx: { id: "iff" },
    });
    expect(creds[0]).toMatchObject({ id: "creds", bottleId: "iff" });
  });

  it("обычное событие — без решений", () => {
    expect(remediesForEvent(base)).toEqual([]);
  });
});
