import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import { runInNewContext } from "node:vm";
import { JSDOM } from "jsdom";

const dom = new JSDOM("", { url: "https://town.example.test/" });
const { document, sessionStorage } = dom.window;
Object.assign(globalThis, { document, sessionStorage });

const dialogPrototype = dom.window.HTMLDialogElement.prototype;
dialogPrototype.showModal = function () { this.open = true; };
dialogPrototype.close = function () {
  this.open = false;
  this.dispatchEvent(new dom.window.Event("close"));
};

async function visit(name, homepage, revision) {
  document.body.innerHTML = `<a data-emergency-link href="/emergency">Emergency · Read this</a>
    <dialog data-emergency="${revision}" ${homepage ? "data-emergency-home" : ""}>
    <h2 tabindex="-1">Boil water order</h2><form method="dialog"><button>Close emergency message</button></form></dialog>`;
  await import(`../assets/emergency.js?${name}`);
  return { ribbon: document.querySelector("a"), dialog: document.querySelector("dialog") };
}

const first = await visit("home", true, "revision-one");
assert(first.dialog.open);
assert.equal(document.activeElement, first.dialog.querySelector("h2"));
first.dialog.close();
assert(!first.dialog.open);
assert.equal(document.activeElement, first.ribbon);
assert.equal(sessionStorage.getItem("muni-emergency-dismissed"), "revision-one");

const interior = await visit("interior", false, "revision-one");
assert(!interior.dialog.open);
assert.equal(interior.ribbon.getAttribute("href"), "/emergency");
interior.ribbon.click();
assert(interior.dialog.open);
interior.dialog.close();

const revisit = await visit("revisit", true, "revision-one");
assert(!revisit.dialog.open);
const newer = await visit("new-revision", true, "revision-two");
assert(newer.dialog.open);
dom.window.close();

test("the service worker can receive an emergency with no open tabs", async () => {
  const handlers = new Map();
  const notifications = [];
  const opened = [];
  const origin = "https://town.example.test";
  let state = {
    active: true,
    revision: "revision-two",
    default_language: "en",
    title: { en: "Boil water order", fr: "Avis d’ébullition" },
    summary: { fr: "Quartier nord." },
  };
  runInNewContext(readFileSync(new URL("../assets/emergency-push-sw.js", import.meta.url), "utf8"), {
    URL, AbortController, setTimeout, clearTimeout,
    fetch: async (path) => {
      assert.equal(path, "/alerts/active.json");
      if (!state) throw new Error("Municipal site unavailable");
      return { ok: true, json: async () => state };
    },
    self: {
      addEventListener: (name, handler) => handlers.set(name, handler),
      location: { origin },
      registration: { showNotification: async (title, options) => notifications.push({ title, ...options }) },
      clients: {
        matchAll: async () => [],
        openWindow: async (url) => opened.push(url),
      },
    },
  });
  const dispatch = async (name, event) => {
    let completion;
    handlers.get(name)({ ...event, waitUntil: (promise) => { completion = promise; } });
    await completion;
  };
  const push = () => dispatch("push", { data: { json: () => ({ language: "fr" }) } });
  await push();
  assert.equal(notifications[0].title, "Avis d’ébullition");
  assert.equal(notifications[0].body, "Quartier nord.");
  let closed = false;
  await dispatch("notificationclick", {
    notification: { data: notifications[0].data, close: () => { closed = true; } },
  });
  assert(closed);
  assert.deepEqual(opened, [`${origin}/emergency?lang=fr`]);
  state = { active: false, revision: "all-clear" };
  await push();
  assert.equal(notifications[1].title, "Fin de l’alerte");
  assert.equal(notifications[0].tag, notifications[1].tag);
  state = { active: false, revision: "expired", expired: true };
  await push();
  assert.equal(notifications[2].title, "Alerte d’urgence expirée");
  state = null;
  await push();
  assert.equal(notifications[3].title, "Mise à jour municipale d’urgence");
});
