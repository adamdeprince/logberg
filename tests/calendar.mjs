import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import { setImmediate } from "node:timers/promises";
import { JSDOM } from "jsdom";

const script = readFileSync(new URL("../assets/calendar-copy.js", import.meta.url), "utf8");

test("calendar copy uses the matching absolute feed URL and reports the result", async () => {
  const dom = new JSDOM(`
    <span data-calendar-subscription>
      <a href="/exports/planning/calendar.ics?lang=fr">Abonnement au calendrier (.ics)</a>
      <button type="button" hidden>Copier l’URL</button>
      <span role="status" data-copied="URL copiée." data-copy-failed="Copiez le lien manuellement."></span>
    </span>
    <span data-calendar-subscription>
      <a href="/calendar.ics?lang=fr">Abonnement au calendrier (.ics)</a>
      <button type="button" hidden>Copier l’URL</button>
      <span role="status" data-copied="URL copiée." data-copy-failed="Copiez le lien manuellement."></span>
    </span>`, { url: "https://town.example.test/subscribe?lang=fr", runScripts: "outside-only" });
  const { document, navigator } = dom.window;
  const writes = [];
  const clipboard = { writeText: async (url) => { writes.push(url); } };
  Object.defineProperty(navigator, "clipboard", { value: clipboard, configurable: true });
  dom.window.eval(script);
  const [planning, town] = document.querySelectorAll("button");
  const [planningStatus, townStatus] = document.querySelectorAll('[role="status"]');
  assert(!planning.hidden && !town.hidden);

  town.click();
  await setImmediate();
  assert.deepEqual(writes, ["https://town.example.test/calendar.ics?lang=fr"]);
  assert.equal(townStatus.textContent, "URL copiée.");
  assert.equal(planningStatus.textContent, "");

  delete navigator.clipboard;
  document.execCommand = (command) => {
    assert.equal(command, "copy");
    const field = document.querySelector("textarea");
    writes.push(field.value.slice(field.selectionStart, field.selectionEnd));
    return true;
  };
  planning.click();
  assert.equal(writes.at(-1), "https://town.example.test/exports/planning/calendar.ics?lang=fr");
  assert.equal(planningStatus.textContent, "URL copiée.");
  assert.equal(document.querySelector("textarea"), null);
  assert.equal(document.activeElement, planning);

  Object.defineProperty(navigator, "clipboard", { value: { writeText: async () => { throw new Error("Denied"); } } });
  document.execCommand = () => false;
  planning.click();
  await setImmediate();
  assert.equal(planningStatus.textContent, "Copiez le lien manuellement.");
  assert.equal(document.querySelector("textarea"), null);
  dom.window.close();
});
