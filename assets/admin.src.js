import { layoutEditor, newBlock, presets, walkBlocks } from "./layout-editor.js";
import { compose } from "./editor.src.js";
import { contrast, defaultBackground, defaultPalette, pageContrastIssue, pageInk } from "./design-language.js";
import { imageSizer } from "./image-sizing.js";
import { translator } from "./locales.js";
import { observeEditorial, provenance, valueChanges } from "./provenance.js";
import { browserHref, isPlaceable, linkedTargets, placementId, widgetTarget } from "./widget-placements.js";
import { destinationTree } from "./link-destination-tree.js";

const root = document.querySelector("#app");
const status = document.querySelector("#announcements");
const phoneLayout = window.matchMedia("(max-width: 49rem), (pointer: coarse) and (max-height: 34rem)");
let data;
let t = translator("en");
let active = new URLSearchParams(window.location.search).get("draft") || sessionStorage.getItem("muni-draft") || "";
let selection;
let provider = sessionStorage.getItem("muni-provider") || "";
let routeEpoch = 0;
let disposePageEditors;
let pageWorkspace;
let agentRun;
let creatingDraft;
let writingHistory;
const retainedWork = [];
let draftSocket, draftWatch;
const toldConflicts = new Map();
const editorial = provenance(
  (id, value) => api("/api/provenance/batches/" + id, { method: "POST", value }),
  (mode) => {
    if (data) data.provenance = mode;
    for (const indicator of document.querySelectorAll("[data-provenance-indicator]")) indicator.hidden = !mode?.enabled;
    for (const editor of document.querySelectorAll("[data-editorial-description]")) {
      if (mode?.enabled) editor.setAttribute("aria-describedby", editor.dataset.editorialDescription);
      else editor.removeAttribute("aria-describedby");
    }
    for (const toggle of document.querySelectorAll("[data-provenance-toggle]")) {
      toggle.textContent = t(mode?.enabled ? "Turn off Full Editorial Provenance" : "Turn on Full Editorial Provenance");
    }
    for (const editor of document.querySelectorAll("[data-editorial-values]")) {
      editor.dispatchEvent(new window.Event("provenance-mode"));
    }
  },
  (error) => announce(t("Editorial activity has not reached the witness log") + " · " + error.message),
);
const provenanceWarning = "Every keystroke in public-content editors becomes a public record, including text you delete, undo, or discard. Independent witnesses can keep copies permanently. Think before you type. Never enter passwords, secrets, or private information.";

phoneLayout.addEventListener("change", ({ matches }) => {
  for (const disclosure of root.querySelectorAll("[data-phone-disclosure]")) {
    if (matches && disclosure.contains(document.activeElement)) continue;
    disclosure.open = !matches;
  }
});

function element(tag, attributes = {}, ...children) {
  const node = document.createElement(tag);
  for (const [key, value] of Object.entries(attributes)) {
    if (key.startsWith("on") && typeof value === "function") node.addEventListener(key.slice(2), value);
    else if (key === "class") node.className = value;
    else if (key === "value") node.value = value ?? "";
    else if (key === "checked") node.checked = Boolean(value);
    else if (key === "disabled") node.disabled = Boolean(value);
    else if (value === true) node.setAttribute(key, "");
    else if (value !== null && value !== undefined && value !== false) node.setAttribute(key, String(value));
  }
  for (const child of children.flat(Infinity)) {
    if (child !== null && child !== undefined && child !== false) node.append(child instanceof Node ? child : String(child));
  }
  return node;
}

const replace = (node, ...children) => node.replaceChildren(...children.flat(Infinity).filter((child) => child !== null && child !== undefined && child !== false));
const row = (...children) => element("div", { class: "row" }, children);
const stack = (...children) => element("div", { class: "stack" }, children);
const panel = (...children) => element("section", { class: "panel stack" }, children);
const list = (...children) => element("ul", { class: "items" }, children);
const button = (label, handler, options = {}) => element("button", { type: "button", onclick: handler, ...options }, t(label));
const text = (value) => element("p", { class: "muted" }, value);
const link = (label, href, attributes = {}) => element("a", { href, ...attributes }, label);
const field = (label, input) => element("label", {}, t(label), input);
const input = (attrs) => element("input", attrs);
const area = (value, options = {}) => element("textarea", { rows: 4, value, ...options });
const report = () => element("p", { class: "output", role: "status" });
const grid = (...children) => element("div", { class: "field-grid" }, children);
const titleOf = (map, language = data?.settings.default_language) => map?.[language] || Object.values(map || {}).find(Boolean) || "";
const editingAllowed = () => data.user.can_edit;
const permitted = (permission, predicate = (scope) => scope.type === "site") => {
  if (data.user.admin) return true;
  const rules = data.user.rules.filter((rule) => rule.permission === permission && predicate(rule.scope));
  return rules.some((rule) => !rule.deny) && !rules.some((rule) => rule.deny);
};

function choose(options, value, attrs = {}) {
  const select = element("select", attrs);
  for (const [id, label] of options) select.append(new Option(label, id));
  select.value = value;
  return select;
}

function announce(message) {
  status.textContent = message;
}

function run(control, feedback, action) {
  return async () => {
    const pending = control.disabled;
    control.disabled = true;
    feedback.classList.remove("error");
    feedback.textContent = data?.user.locale === "es" ? "En curso…" : "Working…";
    try {
      await action();
      if (feedback.isConnected) feedback.textContent = data?.user.locale === "es" ? "Listo." : "Done.";
    } catch (error) {
      feedback.classList.add("error");
      feedback.textContent = error.message;
      if (feedback.hasAttribute("tabindex")) feedback.focus();
    } finally {
      control.disabled = pending;
    }
  };
}

async function api(path, options = {}) {
  const { method = "GET", value, file, signal } = options;
  const headers = { "X-Muni-Request": "admin" };
  if (value !== undefined) headers["Content-Type"] = "application/json";
  if (file) headers["Content-Type"] = "application/octet-stream";
  const response = await fetch(path, {
    method, headers, signal,
    body: file || (value === undefined ? undefined : JSON.stringify(value)),
  });
  if (response.status === 204) return null;
  if (!response.ok) {
    const error = new Error((await response.json().catch(() => ({}))).error || "Request failed");
    error.status = response.status;
    throw error;
  }
  return response.headers.get("Content-Type")?.includes("application/json") ? response.json() : null;
}

function dialog(title, build) {
  return new Promise((resolve) => {
    const heading = element("h2", { id: crypto.randomUUID() }, t(title));
    const modal = element("dialog", { "aria-labelledby": heading.id });
    const closer = button("Cancel", () => modal.close());
    const finish = (value) => { resolve(value); modal.close(); };
    modal.append(heading, build({ close: closer, finish }));
    modal.addEventListener("close", () => { modal.remove(); resolve(null); }, { once: true });
    document.body.append(modal);
    modal.showModal();
  });
}

async function refresh() {
  data = await api("/api/state");
  t = translator(data.user.locale);
  editorial.setMode(data.provenance);
  document.documentElement.lang = data.user.locale;
  document.querySelector(".skip").textContent = t("Skip to content");
  provider = data.providers.includes(provider) ? provider : data.providers[0] || "";
  const owned = data.drafts.filter(({ value }) => value.status === "open" && value.author === data.user.id)
    .sort((a, b) => a.revision - b.revision);
  if (!owned.some((draft) => draft.id === active)) active = owned.at(-1)?.id || "";
  selection = active ? await api("/api/drafts/" + active) : null;
  sessionStorage.setItem("muni-draft", active);
}

function overlay(kind, plural) {
  const all = new Map((data[plural] || []).map(({ id, value }) => [id, value]));
  for (const edit of selection?.edits || []) {
    if (edit.kind !== kind) continue;
    if (edit.value === null) all.delete(edit.target);
    else all.set(edit.target, edit.value);
  }
  return [...all.entries()];
}

const pages = () => overlay("page", "pages");
const virtualHosts = () => overlay("virtual_host", "virtual_hosts");
const documents = () => overlay("document", "documents");
const records = () => overlay("record", "records");
const ordinanceItems = () => overlay("ordinance_item", "ordinance_items");
function editorPages() {
  const list = new Map(pages());
  if (pageWorkspace) list.set(pageWorkspace.id, pageWorkspace.page);
  return [...list];
}
const widgetPlacements = (source = editorPages()) => source.flatMap(([id, page]) => (page.rows || []).flat()
  .map((widget, index) => ({ page: id, pageTitle: page.title, pageSlug: page.slug, index, ...widget })));
const widgets = () => {
  const seen = new Set();
  return widgetPlacements(pages()).filter(widget => !seen.has(widget.id) && seen.add(widget.id));
};
const settings = () => selection?.edits.find((edit) => edit.kind === "settings")?.value || data.settings;

function contentPermissions() {
  const owners = new Map();
  for (const [page, value] of [...data.pages.map(({ id, value }) => [id, value]), ...pages()]) {
    for (const widget of value.rows.flat()) {
      for (const id of widget.calendar_sources?.length ? widget.calendar_sources : [widget.id]) {
        if (!owners.has(id)) owners.set(id, new Set());
        owners.get(id).add(page);
      }
    }
  }
  const original = Object.fromEntries(Object.entries(resourceLists).map(([kind, list]) =>
    [kind, new Map(data[list].map(({ id, value }) => [id, value]))]));
  return (permission, kind, id, value = {}) => {
    const previous = original[kind].get(id);
    const widgetIds = [...(previous?.viewers || []), ...(value.viewers || []), previous?.widget, value.widget];
    const pageIds = kind === "page" ? new Set([id]) : new Set(widgetIds.flatMap((widget) => [...(owners.get(widget) || [])]));
    const matches = (scope) => scope.type === "site" || (scope.kind === kind &&
      (scope.type === "kind" || (scope.type === "resource" && scope.id === id)));
    return permitted(permission, (scope) => matches(scope) || (scope.type === "page" && pageIds.has(scope.id)))
      && [...pageIds].every((page) => permitted(permission, (scope) => matches(scope) || (scope.type === "page" && scope.id === page)));
  };
}

function withdrawButton(allowed, kind, target, value, feedback, after = render) {
  if (kind === "page" && (target === data.settings.home || virtualHosts().some(([, host]) => host.home === target))) return null;
  if (!data[resourceLists[kind]].some(({ id }) => id === target) || !allowed("withdraw", kind, target, value)) return null;
  const control = button("Withdraw", () => {}, { "aria-label": t("Withdraw") + " " + (titleOf(value.title) || target) });
  control.addEventListener("click", run(control, feedback, async () => {
    if (!await dialog("Withdraw from the public site", ({ close, finish }) => stack(
      text(t("This change removes the item from the public site after approval.")),
      element("p", {}, titleOf(value.title)), row(button("Stage withdrawal", () => finish(true)), close)))) return;
    await saveEdits([{ kind, target, value: null }], t("Withdraw from the public site"));
    after();
  }));
  return control;
}
const languages = () => settings().languages;

async function useDraft(id) {
  await flushWorkingHistory();
  active = id;
  await refresh();
  render();
}

async function ensureDraft(name) {
  if (selection) return;
  creatingDraft ||= (async () => {
    const created = await api("/api/drafts", { method: "POST", value: { title: name } });
    active = created.id;
    sessionStorage.setItem("muni-draft", active);
    selection = await api("/api/drafts/" + active);
  })();
  try { await creatingDraft; } finally { creatingDraft = undefined; }
}

async function flushWorkingHistory() {
  await editorial.flush();
  if (writingHistory) return writingHistory;
  writingHistory = (async () => {
    while (retainedWork.length) {
      const entry = retainedWork[0];
      if (!entry.draft) {
        await ensureDraft(t("Working edits"));
        entry.draft = active;
      }
      await api("/api/drafts/" + entry.draft + "/history", { method: "POST", value: entry.value });
      retainedWork.shift();
    }
  })();
  try { await writingHistory; } finally { writingHistory = undefined; }
}

function keepWorkingHistory(kind, target, value) {
  if (!data.settings.save_metadata || !editingAllowed()) return;
  retainedWork.push({ draft: active, value: structuredClone({ kind, target, value }) });
  flushWorkingHistory().catch((error) => announce(t("Working metadata has not been saved") + " · " + error.message));
}

async function saveEdits(edits, title) {
  await flushWorkingHistory();
  await ensureDraft(title);
  await api("/api/drafts/" + active, {
    method: "PUT",
    value: { expected: selection.draft.revision, edits },
  });
  await refresh();
  announce(t("Save to change set") + " ✓");
}

function newChange() {
  return dialog("Create change set", ({ close, finish }) => {
    const name = input({ required: true, autofocus: true });
    const feedback = report();
    const submit = element("button", { class: "primary" }, t("Create"));
    const send = run(submit, feedback, async () => {
      if (!name.reportValidity()) return;
      const created = await api("/api/drafts", { method: "POST", value: { title: name.value } });
      finish(created.id);
    });
    return element("form", { class: "stack", onsubmit: (event) => { event.preventDefault(); send(); } },
      field("Title", name), row(submit, close), feedback);
  });
}

function heading(name, description, action) {
  return element("div", { class: "heading row space" },
    element("div", {}, element("h1", {}, t(name)), description ? text(description) : null), action);
}

function login() {
  watchDraft("");
  agentRun?.abort();
  disposePageEditors?.();
  disposePageEditors = undefined;
  document.documentElement.lang = "en";
  const user = input({ name: "username", autocomplete: "username", required: true });
  const password = input({ name: "password", type: "password", autocomplete: "current-password", required: true });
  const feedback = report();
  const submit = element("button", { class: "primary" }, "Sign in");
  const signIn = run(submit, feedback, async () => {
    await api("/api/login", { method: "POST", value: { username: user.value, password: password.value } });
    const preview = new URLSearchParams(location.search).get("preview");
    if (preview && /^\/changeset\/[0-9a-f-]+(?:[/?]|$)/.test(preview) && !preview.includes("\\")) {
      location.assign(preview);
      return;
    }
    await refresh();
    render();
    document.querySelector("#main")?.focus();
  });
  root.replaceChildren(element("main", { id: "main", class: "login", tabindex: -1 },
    panel(element("p", { class: "brand" }, "Sovereignty"), element("h1", {}, "Site administration"),
      element("form", { class: "stack", onsubmit: (event) => { event.preventDefault(); signIn(); } },
        field("Username", user), field("Password", password), row(submit), feedback))));
}

function nav(current) {
  const items = [
    ["pages", "Pages"], ["documents", "Documents"], ["transcript-suggestions", "Transcript suggestions"], ["ordinances", "Ordinances"], ["records", "Records"], ["changes", "Change sets"],
    ["assist", "AI assistant"], ["requests", "Requests"], ["settings", "Settings"],
    ["design-language", "Design Language"],
  ];
  if (canConnectAI()) items.splice(6, 0, ["ai-connections", "AI connections"]);
  if (permitted("emergency")) items.unshift(["emergency", "Emergency"]);
  if (data.user.admin) items.push(["roles", "Staff roles"]);
  const currentName = items.find(([path]) => path === current)?.[1] || "Pages";
  return element("aside", { class: "admin-nav" },
    element("details", { class: "admin-navigation", open: !phoneLayout.matches, "data-phone-disclosure": true },
      element("summary", {}, t("Menu"), element("span", { class: "muted admin-current-section" }, t(currentName))),
      element("nav", { "aria-label": t("Administration") }, items.map(([path, name]) =>
        link(t(name), "#" + path, { "aria-current": current === path ? "page" : null })))));
}

function draftTools() {
  const mine = data.drafts.filter(({ value }) => value.author === data.user.id && value.status === "open");
  const select = choose([["", t("Select")], ...mine.map(({ id, value }) => [id, value.title])], active,
    { onchange: () => useDraft(select.value).catch((error) => announce(error.message)) });
  return element("div", { class: "tabs row space draft-tools" }, field("Change set", select), row(active ? previewLink(active) : null, button("Create change set", async () => {
    const id = await newChange();
    if (id) await useDraft(id);
  })));
}

function previewLink(id) {
  return link(t("Preview site in new window"), "/changeset/" + encodeURIComponent(id) + "/", {
    target: "_blank", rel: "noopener",
  });
}

function watchDraft(id) {
  if (id === draftWatch || typeof WebSocket === "undefined") return;
  draftWatch = id;
  draftSocket?.close();
  if (!id) return;
  function connect() {
    if (draftWatch !== id) return;
    const url = new URL("/api/draft-updates", location.href);
    url.protocol = location.protocol === "https:" ? "wss:" : "ws:";
    const socket = new WebSocket(url);
    draftSocket = socket;
    let closed = false;
    socket.addEventListener("message", async ({ data: message }) => {
      if (draftSocket !== socket || draftWatch !== id) return;
      const update = JSON.parse(message);
      if (update.provenance) editorial.setMode(update.provenance);
      closed = update.closed;
      const drafts = new Map();
      for (const conflict of update.conflicts || []) {
        if (!drafts.has(conflict.draft)) drafts.set(conflict.draft, []);
        drafts.get(conflict.draft).push(conflict);
      }
      for (const draft of toldConflicts.keys()) if (!drafts.has(draft)) toldConflicts.delete(draft);
      const changed = [...drafts].filter(([draft, conflicts]) => {
        const key = JSON.stringify(conflicts);
        if (toldConflicts.get(draft) === key) return false;
        toldConflicts.set(draft, key);
        return true;
      });
      if (!changed.length) return;
      const open = await dialog("Change set conflict", ({ close, finish }) =>
        stack(text(t("Another change set published an update to something you edited.")),
          row(changed.map(([draft]) => button(
            (data.drafts.find(({id}) => id === draft)?.value.title || t("Change set")) + " · " + t("Review conflict"),
            () => finish(draft), { class: "primary" })), close)));
      if (open) {
        if (location.hash === "#changes/" + open) render();
        else location.hash = "changes/" + open;
      }
    });
    socket.addEventListener("close", () => {
      if (!closed && draftSocket === socket && draftWatch === id) setTimeout(connect, 1500);
    });
  }
  connect();
}

function render() {
  agentRun?.abort();
  disposePageEditors?.();
  disposePageEditors = undefined;
  pageWorkspace = undefined;
  routeEpoch++;
  const [current = "pages", id, section] = location.hash.slice(1).split("/").filter(Boolean);
  watchDraft("staff");
  const main = element("main", { id: "main", tabindex: -1, class: "admin-main" });
  const header = element("header", { class: "admin-header row space" },
    element("div", { class: "row" }, element("span", { class: "brand" }, titleOf(data.settings.name)), element("span", { class: "admin-header-label" }, t("Administration"))),
    element("div", { class: "row admin-header-actions" }, link(t("View public site"), data.origin), button("Sign out", async () => {
      try { await flushWorkingHistory(); } catch (error) { announce(error.message); return; }
      await api("/api/logout", { method: "POST" });
      active = "";
      selection = null;
      login();
    })));
  const policy = element("p", { class: "provenance-indicator", "data-provenance-indicator": "",
    hidden: !editorial.mode()?.enabled }, t("Full Editorial Provenance is active. Edits in public-content editors are public records."));
  root.replaceChildren(header, element("div", { class: "admin-shell" }, nav(current), main));
  main.append(policy);
  if (editingAllowed()) main.append(draftTools());
  const box = element("div", { class: "stack" });
  main.append(box);
  if (current === "pages") id ? openPage(box, id) : pageIndex(box);
  else if (current === "documents") documentIndex(box);
  else if (current === "transcript-suggestions") transcriptSuggestions(box);
  else if (current === "ordinances") ordinanceIndex(box, id, section);
  else if (current === "records") recordIndex(box, id);
  else if (current === "changes") id ? openChanges(box, id, routeEpoch) : changeIndex(box);
  else if (current === "assist") assistant(box);
  else if (current === "ai-connections") aiConnections(box, routeEpoch);
  else if (current === "requests") requestIndex(box);
  else if (current === "settings") siteSettings(box);
  else if (current === "design-language") designLanguage(box);
  else if (current === "roles") staffRoles(box);
  else if (current === "emergency" || current === "emergency-presets") emergencySettings(box, current === "emergency-presets", routeEpoch);
  else pageIndex(box);
}

function pageIndex(box) {
  const allowed = contentPermissions();
  const feedback = report();
  box.append(heading("Pages", null,
    allowed("edit_content", "page", "") ? button("Create page", () => { location.hash = "pages/new"; }, { class: "primary" }) : null));
  const { home, default_language } = settings();
  const index = list(pages().map(([id, page]) => {
    const title = titleOf(page.title, default_language);
    const path = page.presentation?.paths?.[default_language] || (id === home ? "/" : "/pages/" + page.slug);
    return element("li", {},
      allowed("edit_content", "page", id) ? link(title, "#pages/" + id) : element("span", {}, title),
      element("span", { class: "muted" }, path),
      withdrawButton(allowed, "page", id, page, feedback));
  }));
  index.classList.add("page-index");
  box.append(panel(index), feedback);
}

function localeControl(language, callback) {
  if (languages().length < 2) return null;
  const select = choose(languages().map((lang) => [lang, lang]), language,
    { onchange: () => callback(select.value) });
  return field("Editing language", select);
}

function localizedField(label, object, lang, options = {}) {
  const control = options.multiline ? area(object[lang] || "", { lang, dir: "auto" })
    : input({ value: object[lang] || "", lang, dir: "auto" });
  if (options.placeholder) control.placeholder = options.placeholder;
  control.addEventListener("input", () => { object[lang] = control.value; });
  const container = stack(field(label, control));
  const other = Object.entries(object).find(([locale, value]) => locale !== lang && value.trim());
  if (provider && other && languages().length > 1) {
    const feedback = report();
    const translate = button("Translate with AI", () => {}, {});
    translate.addEventListener("click", run(translate, feedback, async () => {
      const result = await api("/api/ai", { method: "POST", value: {
        provider, task: "translate", source: other[0], target: lang, text: other[1],
      } });
      control.value = result.text;
      object[lang] = result.text;
      control.focus();
    }));
    container.append(row(translate, feedback));
  }
  return container;
}

const kinds = {
  layout: "Layout", content: "Content", banner: "Banner", menu: "Menu", documents: "Document viewer", ordinances: "Ordinances", records: "Record viewer",
  calendar: "Calendar", traffic: "Traffic", blog: "Blog", notice: "Notice", contact: "Contact card", form: "Form", search: "Search", weather: "Weather", embed: "External embed", citizen_account: "Log in / create account",
  service_guide: "Service Guide",
};

function blankWidget(type) {
  if (type.startsWith("layout:")) {
    const preset=type.split(":")[1];
    return { id:crypto.randomUUID(), type:"layout", title:{[settings().default_language]:presets[preset]}, block:newBlock(preset,settings().default_language) };
  }
  return {
    id: crypto.randomUUID(), type, title: {},
    ...({
      content: { html: {}, images: [] },
      banner: { text: {}, image: null, search: false },
      menu: { links: [] },
      records: { fields: [] },
      calendar: { fields: [], calendar_sources: [] },
      blog: { posts: [] },
      notice: { text: {}, starts: "", ends: "" },
      contact: { text: {}, links: [] },
      service_guide: { summary: {}, office: {}, fees: {}, requirements: [], steps: [], actions: [] },
      form: { fields: [] },
      embed: { url: "" },
      weather: { zip: "" },
    }[type] || {}),
  };
}

function addWidget(allowBanner = true) {
  return dialog("Add a widget", ({ close, finish }) => {
    const kind = choose([...Object.entries(kinds).filter(([id]) => id !== "layout" && (allowBanner || id !== "banner")),
      ...Object.entries(presets).map(([id,label])=>["layout:"+id,label])]
      .map(([id, label]) => [id, t(label)]), "content");
    const identities = widgetChoices(settings().default_language);
    const existing = choose(identities.map(item => [item.key, item.label]), identities[0]?.key);
    return stack(field("Select a type", kind), row(button("Create", () => finish(blankWidget(kind.value)), { class: "primary" })),
      identities.length ? stack(field("Existing widget identity", existing), row(button("Place existing widget", () => {
        const { page, pageTitle, pageSlug, index, ...widget } = identities.find(item => item.key === existing.value).placements[0];
        finish({ ...structuredClone(widget), placement: crypto.randomUUID() });
      }))) : null,
      row(close));
  });
}

function openPage(box, currentId) {
  const isNew = currentId === "new";
  const id = isNew ? crypto.randomUUID() : currentId;
  const existing = pages().find(([value]) => value === id)?.[1];
  if (!isNew && !existing) { box.append(heading("Pages"), text("Page not found.")); return; }
  if (!contentPermissions()("edit_content", "page", id)) {
    box.append(heading("Pages"), text(t("This account does not have permission to edit this page.")));
    return;
  }
  const page = structuredClone(existing || { title: {}, slug: "", rows: [] });
  page.rows ||= [];
  pageWorkspace = { id, page };
  const sourceVersion = () => JSON.stringify([
    pages().find(([key]) => key === id)?.[1],
    data.pages.find(value => value.id === id)?.revision,
  ]);
  let savedSource = sourceVersion();
  let repairingLinks = false;
  const redirects = new Map();
  const banners = page.rows.flat().filter((widget) => widget.type === "banner").map((widget) => [widget]);
  const contentRows = page.rows.map((row) => row.filter((widget) => widget.type !== "banner")).filter((row) => row.length);
  page.rows = [...banners, ...contentRows];
  let lang = settings().default_language;
  const preview = element("div", { class: "stack page-editor-layout" });
  const keepPage = trackWorkingValue(preview, () => ({ kind: "page", target: id, language: lang }), () => page);
  preview.addEventListener("input", (event) => {
    if (!event.target.closest(".composer")) keepPage();
  });
  preview.addEventListener("change", (event) => {
    if (!event.target.closest(".composer") && ["SELECT", "INPUT"].includes(event.target.tagName)
        && (event.target.tagName === "SELECT" || event.target.type === "checkbox")) keepPage();
  });
  const paintSurface = () => {
    const background = page.background || defaultBackground;
    preview.style.setProperty("--content-background", background);
    preview.style.setProperty("--content-foreground", page.background ? pageInk(background) : "var(--ink)");
  };
  paintSurface();
  const expanded = new Map();
  let editors = [];
  const dispose = () => {
    for (const instance of editors) instance.destroy();
    editors = [];
  };
  disposePageEditors = dispose;
  const feedback = report();
  feedback.tabIndex = -1;
  const pageHeading = heading(isNew ? "Create page" : "Edit page", isNew ? null : titleOf(page.title), link(t("Pages"), "#pages"));
  const save = button("Save to change set", () => {}, { class: "primary", disabled: !editingAllowed() });
  save.addEventListener("click", run(save, feedback, async () => {
    if (preview.querySelector('input[name="banner-height"]:invalid')?.reportValidity() === false) {
      throw new Error(t("Enter a positive whole-number banner height or leave it blank."));
    }
    if (repairingLinks) {
      const draft = active;
      await refresh();
      if (active !== draft || sourceVersion() !== savedSource) {
        throw new Error(t("This page changed in another tab. Reopen it before saving placement changes."));
      }
    }
    if (Object.keys(settings().calendars || {}).length) {
      const existing = new Set(widgets().map(widget => widget.id));
      if (page.rows.flat().some(widget => widget.type === "calendar" &&
          !existing.has(widget.id) && !widget.calendar_sources?.length)) {
        throw new Error(t("Select at least one calendar for each new calendar widget."));
      }
    }
    const edits = [{ kind: "page", target: id, value: structuredClone(page) }];
    if (redirects.size) {
      for (const source of linkSources()) {
        if (source.kind === "emergency") continue;
        const value = structuredClone(source.value);
        if (!linkedTargets({ ...source, value }, target => followReplacement(redirects, target)).changed) continue;
        if (source.kind === "page" && source.id === id) edits[0].value = value;
        else edits.push({ kind: source.kind, target: source.id, value, observed_revision: source.revision });
      }
    }
    await saveEdits(edits, titleOf(page.title) || "Page edits");
    savedSource = sourceVersion();
    redirects.clear();
    if (repairingLinks) {
      const saved = pages().find(([key]) => key === id)?.[1];
      if (saved) page.rows = structuredClone(saved.rows);
      repairingLinks = false;
      rerender();
    }
    if (isNew) location.hash = "pages/" + id;
    else if (save.isConnected) {
      document.querySelector(".draft-tools")?.replaceWith(draftTools());
      const caption = pageHeading.querySelector("p");
      if (caption) caption.textContent = titleOf(page.title);
    }
  }));
  const rerender = (focusId) => {
    for (const details of preview.querySelectorAll(".widget-settings")) expanded.set(details.id, details.open);
    dispose();
    const slug = input({ value: page.slug, oninput: () => { page.slug = slug.value; }, spellcheck: "false" });
    const content = page.rows.map((items, rowIndex) => {
      const banner = items[0].type === "banner";
      const canMoveTo = (index) => page.rows[index] && (page.rows[index][0].type === "banner") === banner;
      const tools = row(
        button("Up", () => move(rowIndex, -1), { id: "row-up-" + rowIndex, "aria-label": t("Up") + " " + (rowIndex + 1), disabled: !canMoveTo(rowIndex - 1) }),
        button("Down", () => move(rowIndex, 1), { id: "row-down-" + rowIndex, "aria-label": t("Down") + " " + (rowIndex + 1), disabled: !canMoveTo(rowIndex + 1) }),
        banner ? null : button("Add beside", async () => {
          const item = await addWidget(false);
          if (item) { items.push(item); openWidget(item); }
        }), items.length > 1 && button("Swap widgets", () => {
          items.reverse();
          rerender("edit-" + placementId(items[0]));
          announce(t("Swap widgets") + " ✓");
        }),
      );
      const cards = element("div", { class: "layout-row" }, items.map((widget, column) => {
        const title = titleOf(widget.title, lang) || t(kinds[widget.type]);
        const detailsId = "edit-" + placementId(widget);
        const details = element("details", { id: detailsId, class: "widget-settings", open: expanded.get(detailsId) ?? !phoneLayout.matches }, element("summary", {}, title));
        const mount = () => {
          if (!details.open || details.childElementCount !== 1) return;
          const first = page.rows.flat().find(entry => entry.id === widget.id);
          if (first !== widget) {
            const editorId = "edit-" + placementId(first);
            details.append(text(t("This placement shares its content with another widget on this page.")),
              button("Edit shared widget", () => {
                const source = document.getElementById(editorId);
                source.open = true;
                source.querySelector("summary").focus();
              }));
          } else {
            details.append(widgetEditor(widget, lang, editors, page, () => {
              for (const other of page.rows.flat().filter(entry => entry !== widget && entry.id === widget.id)) {
                const { placement, ...definition } = structuredClone(widget);
                for (const key of Object.keys(other)) if (key !== "placement") delete other[key];
                Object.assign(other, definition);
              }
              keepPage();
            }, id));
          }
        };
        mount();
        details.addEventListener("toggle", () => { if (details.isConnected) mount(); });
        return element("article", { class: "widget-card" }, details, row(
          items.length > 1 ? button("Full width", () => {
            page.rows.splice(rowIndex, 1, ...items.map((item) => [item]));
            rerender("edit-" + placementId(widget));
          }) : null,
          button("Remove", async () => {
            try {
              const result = await planPlacementRemoval(widget, lang, redirects, id);
              if (!result) return;
              if (result.target) for (const target of result.targets) redirects.set(target, result.target);
              repairingLinks ||= result.targets.size > 0;
              items.splice(items.indexOf(widget), 1);
              if (!items.length) page.rows.splice(page.rows.indexOf(items), 1);
              rerender("add-widget");
            } catch (error) { announce(error.message); }
          }, { "aria-label": t("Remove") + " " + title }),
        ));
      }));
      return panel(element("div", { class: "row space" }, element("h2", {}, (data.user.locale === "es" ? "Fila " : "Row ") + (rowIndex + 1)), tools), cards);
    });
    const background = button("Page background", async () => {
      const picked = await pageBackground(page);
      if (picked) {
        page.background = picked.value;
        paintSurface();
        keepPage();
      }
    });
    const metadata=element("details",{},element("summary",{},t("Page template and public addresses")));
    const template=choose([["municipal","Municipal"],["landing","Landing page"],["article","Article"]], page.presentation?.template||"municipal");
    const meta=page.presentation || {template:"municipal",paths:{},description:{}};
    template.onchange=()=>{meta.template=template.value;page.presentation=meta;keepPage();};
    const address=input({value:meta.paths[lang],placeholder:"/features/example.html",oninput:()=>{
      if(address.value.trim())meta.paths[lang]=address.value.trim();else delete meta.paths[lang];
      page.presentation=meta;keepPage();
    }});
    const description=localizedField("Page description",meta.description,lang,{multiline:true});
    description.oninput=()=>{page.presentation=meta;keepPage();};
    metadata.append(stack(field("Template",template),field("Public path for this language",address),description));
    replace(preview,
      panel(grid(localizedField("Page title", page.title, lang), field("URL slug", slug)),
        row(localeControl(lang, (language) => { lang = language; rerender(); }), background),metadata),
      content,
      row(button("Add a widget", async () => {
        const item = await addWidget();
        if (item) {
          const afterBanners = page.rows.filter((items) => items[0].type === "banner").length;
          page.rows.splice(item.type === "banner" ? afterBanners : page.rows.length, 0, [item]);
          openWidget(item);
        }
      }, { id: "add-widget" })),
    );
    if (focusId) {
      keepPage();
      const control = document.getElementById(focusId);
      (control && (control.matches("details") ? control.querySelector("summary") : control))?.focus();
    }
  };
  function openWidget(widget) {
    const id = "edit-" + placementId(widget);
    expanded.set(id, true);
    rerender(id);
  }
  function move(position, direction) {
    const destination = position + direction;
    [page.rows[position], page.rows[destination]] = [page.rows[destination], page.rows[position]];
    rerender("row-" + (direction < 0 ? "up-" : "down-") + destination);
    const current = document.activeElement;
    if (current === document.body) document.getElementById("edit-" + placementId(page.rows[destination][0]))?.querySelector("summary")?.focus();
    announce("Row moved to position " + (destination + 1));
  }
  rerender();
  box.classList.add("page-editor");
  box.append(pageHeading, element("div", { class: "page-editor-actions row" }, save, feedback), preview);
}

function widgetEditor(widget, lang, editors, page, keepPage, pageId) {
  const box = stack(localizedField("Widget title", widget.title, lang));
  if (widgetPlacements().some(other => other.id === widget.id && placementId(other) !== placementId(widget))) {
    box.append(text(t("Edits to this widget appear in all its placements.")));
  }
  const context = { kind: "page", target: pageId, widget: widget.id };
  editorialScope(box, () => ({ ...context, language: lang }), widget.type === "service_guide");
  const inherited = settings().design_language?.fonts?.[widget.type] || settings().design_language?.fonts?.site;
  const font = fontControl(widget.font, "Use component default", (value) => {
    if (value) widget.font = value;
    else delete widget.font;
    paintFont();
    keepPage();
  });
  const sample = text(t("Sample text"));
  function paintFont() { paintFontSample(sample, widget.font || inherited); }
  paintFont();
  box.append(grid(field("Font", font), sample));
  if (widget.type === "layout") {
    box.append(layoutEditor(widget,page,lang,keepPage,{
      element,stack,row,field,input,button,choose,localizedField,titleOf,chooseLink,assetDialog,placementId,replace,
    }));
  }
  if (widget.type === "banner") {
    const controls = stack();
    function updateBanner() {
      replace(controls,
        widget.image && element("img", { class: "asset-preview", src: "/media/" + widget.image.asset, alt: titleOf(widget.image.accessibility.description, lang) }),
        row(button(widget.image ? "Edit banner image" : "Add banner image", async () => {
          const original = widget.image ? { ...widget.image, filename: t("Banner image") } : null;
          const chosen = await assetDialog(lang, { imageOnly: true, original });
          if (chosen) {
            widget.image = { asset: chosen.asset, accessibility: chosen.accessibility, display_width: chosen.display_width };
            updateBanner();
            keepPage();
          }
        }), widget.image && button("Remove image", () => { widget.image = null; updateBanner(); keepPage(); })));
    }
    updateBanner();
    const heightHelp = text(t("Leave blank for automatic height. The banner can grow to fit its content."));
    heightHelp.id = crypto.randomUUID();
    const height = input({ type: "number", name: "banner-height", min: 1, max: 4294967295, step: 1, inputmode: "numeric",
      value: widget.height_px, "aria-describedby": heightHelp.id, oninput: () => {
        widget.height_px = height.value ? height.valueAsNumber : null;
      } });
    const search = input({ type: "checkbox", checked: widget.search,
      onchange: () => { widget.search = search.checked; keepPage(); } });
    box.append(localizedField("Banner text", widget.text, lang, { multiline: true }),
      field("Banner height (px)", height), heightHelp,
      element("label", {}, search, " " + t("Show site search")), controls);
  }
  if (widget.type === "content") box.append(richEditor(widget, lang, editors, page.background || defaultBackground, keepPage, "Content", true, null, context));
  if (widget.type === "blog") box.append(blogEditor(widget, lang, page.background || defaultBackground, keepPage, context));
  if (widget.type === "service_guide") box.append(serviceGuideEditor(widget, lang, keepPage, context));
  if (widget.type === "menu") {
    const theme = () => ({
      foreground: widget.colors?.foreground || (page.background ? pageInk(page.background) : "#172d24"),
      background: widget.colors?.background || page.background || defaultBackground,
    });
    const buttonSample = element("span", { class: "color-sample" }, t("Sample button"));
    const sample = element("div", { class: "row color-sample" }, t("Sample text"), buttonSample);
    const paintColors = () => {
      const { foreground, background } = theme();
      sample.style.color = foreground;
      sample.style.backgroundColor = background;
      buttonSample.style.color = widget.button_colors?.foreground || "";
      buttonSample.style.backgroundColor = widget.button_colors?.background || "";
    };
    const colors = button("Menu colors", async () => {
      const background = page.background || defaultBackground;
      const color = await textColor(widget.colors, background, {
        foreground: page.background ? pageInk(background) : "#172d24",
        pair: true,
      });
      if (!color) return;
      if (color.foreground) widget.colors = color;
      else delete widget.colors;
      paintColors();
      keepPage();
    });
    const buttonColors = button("Menu button colors", async () => {
      const { foreground, background } = theme();
      const color = await textColor(widget.button_colors, background, {
        foreground, pair: true, inheritPair: "Use menu colors", title: "Menu button colors",
      });
      if (!color) return;
      if (color.foreground) widget.button_colors = color;
      else delete widget.button_colors;
      paintColors();
      keepPage();
    });
    const editHtml = (item) => dialog("Edit HTML menu item", ({ finish }) => {
      const views = [];
      const { foreground, background } = theme();
      const editor = richEditor(item, lang, views, background, keepPage, "HTML menu item", true, foreground, context);
      editor.style.setProperty("--content-background", background);
      editor.style.setProperty("--content-foreground", foreground);
      queueMicrotask(() => editor.closest("dialog")?.addEventListener("close", () => {
        for (const view of views) view.destroy();
      }, { once: true }));
      return stack(editor, row(button("Done", () => finish(true))));
    });
    paintColors();
    box.append(menuLayout(widget, keepPage), row(colors, buttonColors, sample), linkEditor(widget.links, lang, keepPage, { icons: true, editHtml }));
  }
  if (widget.type === "contact") box.append(linkEditor(widget.links, lang, keepPage));
  if (["records", "form"].includes(widget.type)) box.append(fieldEditor(widget.fields, lang, keepPage));
  if (["notice", "contact"].includes(widget.type)) box.append(localizedField("Content", widget.text, lang, { multiline: true }));
  if (widget.type === "notice") {
    box.append(grid(...[["starts", "Starts"], ["ends", "Ends"]].map(([name, label]) => {
      const control = input({ value: widget[name], type: "date", oninput: () => { widget[name] = control.value; } });
      return field(label, control);
    })));
  }
  if (widget.type === "traffic") {
    const example = input({ type: "checkbox", checked: !!widget.sample,
      onchange: () => { widget.sample = example.checked; keepPage(); } });
    box.append(localizedField("Introduction", widget.text ||= {}, lang, { multiline: true }),
      element("label", {}, example, " " + t("Show a separate example week with fictional counts")));
  }
  if (widget.type === "weather") {
    const zip = input({ value: widget.zip, inputmode: "numeric", pattern: "[0-9]{5}",
      oninput: () => { widget.zip = zip.value; } });
    box.append(field("ZIP code", zip));
  }
  if (widget.type === "embed") {
    const url = input({ type: "url", value: widget.url, oninput: () => { widget.url = url.value; } });
    box.append(field("HTTPS embed URL", url));
  }
  if (widget.type === "documents") {
    const materials = input({ type: "checkbox", checked: widget.meeting_materials,
      onchange: () => { widget.meeting_materials = materials.checked; keepPage(); } });
    box.append(element("label", {}, materials, " " + t("Include documents in the meetings feed")),
      link(t("Documents"), "#documents"));
  }
  if (widget.type === "calendar") {
    const sources = widget.calendar_sources ||= [];
    const calendars = Object.entries(settings().calendars || {});
    const choices = element("fieldset", {}, element("legend", {}, t("Calendars to display")));
    const ownFields = fieldEditor(widget.fields, lang, keepPage);
    const legacy = !sources.length && (widget.fields.length || records().some(([, record]) => record.widget === widget.id));
    const refreshSources = () => {
      ownFields.style.display = calendars.length && !legacy ? "none" : "";
      for (const checkbox of choices.querySelectorAll("input")) {
        checkbox.disabled = !!legacy || (checkbox.checked && sources.length === 1);
      }
    };
    for (const [id, name] of calendars) {
      const check = input({ type: "checkbox", checked: sources.includes(id), onchange: () => {
        if (check.checked) sources.push(id);
        else sources.splice(sources.indexOf(id), 1);
        refreshSources();
        keepPage();
      } });
      choices.append(element("label", {}, check, " " + titleOf(name)));
    }
    if (legacy) choices.append(text(t("This widget owns its events. Add a new widget to display shared calendars.")));
    else if (!calendars.length) choices.append(text(t("Create shared calendars in Settings to combine events here.")));
    refreshSources();
    box.append(choices, ownFields);
    const view = choose([["list", t("Event list")], ["month", t("Month")]], widget.calendar_month_view ? "month" : "list");
    view.addEventListener("change", () => {
      widget.calendar_month_view = view.value === "month";
      keepPage();
    });
    box.append(field("Default calendar view", view));
    const slug = input({ value: widget.calendar_slug, spellcheck: "false", oninput: () => {
      widget.calendar_slug = slug.value.trim() || null;
      keepPage();
    } });
    box.append(field("Calendar URL name", slug), text(t("For example, planning publishes a feed at /calendar/planning.ics.")));
  }
  if (widget.type === "ordinances") box.append(link(t("Manage ordinance items"), "#ordinances/" + widget.id));
  if (["records", "calendar"].includes(widget.type)) box.append(link(t("Records"), "#records"));
  return box;
}

function serviceGuideEditor(guide, lang, keepPage, context) {
  const section = (caption, ...children) =>
    element("fieldset", { class: "stack" }, element("legend", {}, t(caption)), ...children);
  return stack(
    localizedField("Service summary", guide.summary, lang, { multiline: true }),
    localizedField("Responsible office", guide.office, lang),
    localizedField("Fees", guide.fees, lang, { multiline: true }),
    section("What you need", serviceItems(guide.requirements, "ul", "Add requirement", () => ({}),
      (requirement) => localizedField("Requirement", requirement, lang), keepPage)),
    section("Steps", serviceItems(guide.steps, "ol", "Add step", () => ({ title: {}, description: {} }),
      (step) => stack(localizedField("Step title", step.title, lang),
        localizedField("Step details", step.description, lang, { multiline: true })), keepPage)),
    section("Apply or get help", linkEditor(guide.actions, lang, keepPage, {
      addLabel: "Add action",
      editorialContext: () => ({ ...context, language: lang }),
    })),
  );
}

function serviceItems(items, tag, addLabel, create, fields, changed) {
  const entries = element(tag, { class: "items service-items" });
  const add = button(addLabel, () => {
    items.push(create());
    update(items.length - 1);
  });
  function update(index) {
    paint();
    changed();
    (entries.children[index]?.querySelector("input, textarea") || add).focus();
  }
  function move(from, to) {
    [items[from], items[to]] = [items[to], items[from]];
    update(to);
  }
  function paint() {
    replace(entries, items.map((item, index) => element("li", {}, stack(
      fields(item),
      row(button("Up", () => move(index, index - 1), { disabled: index === 0 }),
        button("Down", () => move(index, index + 1), { disabled: index === items.length - 1 }),
        button("Remove", () => {
          items.splice(index, 1);
          update(Math.min(index, items.length - 1));
        }))))));
    entries.hidden = !items.length;
  }
  paint();
  return stack(entries, row(add));
}

function blogEditor(widget, lang, background, keepPage, context) {
  const posts = widget.posts ||= [];
  const list = element("ul", { class: "items" });
  const paint = () => replace(list, [...posts].reverse().sort((a, b) => b.date.localeCompare(a.date)).map(post => {
    const title = titleOf(post.title, lang);
    return element("li", {}, row(
      element("span", {}, title), element("time", { datetime: post.date, class: "muted" }, post.date),
      button("Edit", () => editPost(post), { "aria-label": t("Edit") + " " + title }),
      button("Remove", () => {
        posts.splice(posts.indexOf(post), 1);
        keepPage();
        paint();
        (list.querySelector("button") || add).focus();
      }, { "aria-label": t("Remove") + " " + title }),
    ));
  }));
  async function editPost(existing) {
    const post = structuredClone(existing || { id: crypto.randomUUID(), title: {}, date: "", html: {}, images: [] });
    post.images ||= [];
    const saved = await dialog(existing ? "Edit blog post" : "Add blog post", ({ close, finish }) => {
      const views = [];
      const date = input({ type: "date", value: post.date, required: true });
      const reference = { ...context, post: post.id };
      const content = richEditor(post, lang, views, background, () => {}, "Post content", true, null, reference);
      const feedback = report();
      const form = element("form", { class: "stack", onsubmit: (event) => {
        event.preventDefault();
        if (!Object.values(post.title).some(title => title.trim())) {
          feedback.textContent = t("Enter a post title.");
          return;
        }
        post.date = date.value;
        finish(post);
      } }, localizedField("Post title", post.title, lang), field("Publication date", date), content,
      feedback, row(element("button", { type: "submit", class: "primary" }, t("Apply")), close));
      editorialScope(form, () => ({ ...reference, language: lang }));
      queueMicrotask(() => form.closest("dialog")?.addEventListener("close", () => {
        for (const view of views) view.destroy();
      }, { once: true }));
      return form;
    });
    if (!saved) return;
    if (existing) posts[posts.indexOf(existing)] = saved;
    else posts.push(saved);
    keepPage();
    paint();
    add.focus();
  }
  const add = button("Add blog post", () => editPost());
  paint();
  return stack(list, row(add));
}

function editorialScope(node, context, mark = false) {
  const session = crypto.randomUUID();
  const scope = () => ({ ...context(), session, draft: active || undefined });
  const steps = observeEditorial(node, editorial, scope);
  if (mark) {
    const indicator = element("p", { class: "provenance-indicator", "data-provenance-indicator": "",
      id: session, hidden: !editorial.mode()?.enabled }, t("Full Editorial Provenance is active. Keystrokes are public."));
    node.append(indicator);
  }
  return { steps, scope, description: mark ? session : null };
}

function trackWorkingValue(node, context, read) {
  const trace = editorialScope(node, context);
  node.dataset.editorialValues = "";
  let previous;
  const reset = () => { previous = editorial.mode()?.enabled ? structuredClone(read()) : undefined; };
  node.addEventListener("provenance-mode", reset);
  reset();
  return () => {
    const value = read();
    const { kind, target } = context();
    if (editorial.mode()?.enabled && previous !== undefined) {
      const changes = valueChanges(previous, value);
      if (changes.length) {
        editorial.record(trace.scope(), { type: "working_change", changes: structuredClone(changes) });
        previous = structuredClone(value);
      }
    }
    keepWorkingHistory(kind, target, value);
  };
}

function richEditor(widget, lang, editors, background, keepPage, label = "Content", attachToDraft = true, menuInk, context) {
  const box = stack();
  const area = element("div");
  const makeEditor = () => {
    const surface = element("div");
    area.replaceChildren(surface);
    const trace = context && editorialScope(surface, () => ({ ...context, language: lang, editor: label }), true);
    const editor = compose(surface, {
      html: widget.html[lang],
      label: t(label) + " (" + lang + ")",
      compact: phoneLayout.matches,
      change: (html) => { widget.html[lang] = html; keepPage(); },
      editorial: trace?.steps,
      editorialDescription: trace?.description,
      editorialActive: editorial.mode()?.enabled,
      chooseLink: (label, target, options) => chooseLink(lang, label, target, { ...options, editorialContext: trace?.scope }),
      chooseColor: (current) => textColor(current, background, menuInk ? { foreground: menuInk, menu: true } : {}),
      chooseColumnWidth: columnWidth,
      chooseImage: async () => {
        const result = await assetDialog(lang, { imageOnly: true, attachToDraft, editorialContext: context });
        if (!result) return null;
        widget.images.push({ asset: result.asset, accessibility: result.accessibility });
        return { asset: result.asset, display_width: result.display_width,
          alt: result.accessibility.mode === "decorative" ? "" : titleOf(result.accessibility.description, lang) };
      },
      text: t,
    });
    editors.push(editor);
    return editor;
  };
  let editor = makeEditor();
  box.append(area);
  const other = Object.entries(widget.html).find(([locale, html]) => locale !== lang && html.trim());
  if (provider && other && languages().length > 1) {
    const feedback = report();
    const translate = button("Translate with AI", () => {});
    translate.addEventListener("click", run(translate, feedback, async () => {
      const result = await api("/api/ai", { method: "POST", value: {
        provider, task: "translate", source: other[0], target: lang, text: other[1], html: true,
      } });
      widget.html[lang] = result.text;
      if (context) editorial.record({ ...context, language: lang, editor: label, draft: active || undefined },
        { type: "translation", html: result.text });
      keepPage();
      editor.destroy();
      editor = makeEditor();
      editor.focus();
    }));
    box.append(row(translate, feedback));
  }
  return box;
}

function widgetChoices(lang, excluded = new Set()) {
  const byId = new Map();
  for (const widget of widgetPlacements().filter(isPlaceable)) {
    if (excluded.has("placement:" + placementId(widget))) continue;
    const key = "widget:" + widget.id;
    if (!byId.has(key)) {
      const title = titleOf(widget.title, lang);
      const typeLabel = t(kinds[widget.type]);
      byId.set(key, { key, type: widget.type, name: title || typeLabel,
        label: title ? title + " · " + typeLabel : typeLabel, placements: [] });
    }
    byId.get(key).placements.push(widget);
  }
  const choices = [...byId.values()];
  const counts = new Map();
  for (const { label } of choices) counts.set(label, (counts.get(label) || 0) + 1);
  for (const choice of choices) {
    if (counts.get(choice.label) > 1) {
      const suffix = " · " + placementLabel(choice.placements[0], lang);
      choice.label += suffix;
      choice.name += suffix;
    }
  }
  return choices.sort((a, b) => a.label.localeCompare(b.label, data.user.locale));
}

function placementLabel(widget, lang) {
  const page = titleOf(widget.pageTitle, lang) || t("Untitled page");
  const slug = widget.pageSlug ? " (/" + widget.pageSlug + ")" : "";
  return page + slug + " · " + t("Widget position") + " " + (widget.index + 1);
}

function linkDestinations(lang, previous, excluded) {
  const sort = (a, b) => a.label.localeCompare(b.label, data.user.locale);
  const targets = (group, items) => ({
    id: group,
    label: t(group),
    children: items.filter(item => !excluded.has(item.target)),
  });
  const types = new Map();
  for (const widget of widgetChoices(lang, excluded)) {
    const type = "widgets/" + widget.type;
    if (!types.has(type)) {
      types.set(type, { id: type, label: t(kinds[widget.type]), children: [] });
    }
    const placements = widget.placements.map(placement => ({
      target: "placement:" + placementId(placement),
      label: placementLabel(placement, lang),
      linkLabel: widget.label,
    })).sort(sort);
    if (previous === widget.key && !excluded.has(previous)) {
      placements.push({ target: previous, label: t("Widget’s own page"), linkLabel: widget.label });
    }
    types.get(type).children.push({ id: widget.key, label: widget.name, children: placements });
  }
  return [
    targets("Pages", editorPages().map(([id, page]) => {
      const label = titleOf(page.title, lang) || page.slug || t("Untitled page");
      return { target: "page:" + id, label, search: page.slug, linkLabel: t("Pages") + " · " + label };
    }).sort(sort)),
    targets("Sections",editorPages().flatMap(([id,page])=>page.rows.flat().flatMap(widget=>
      [...walkBlocks(widget.block)].filter(b=>b.anchor).map(b=>({
        target:"page:"+id+"#"+b.anchor,label:(titleOf(page.title,lang)||page.slug)+" · #"+b.anchor,
      }))))),
    { id: "widgets", label: t("Widgets"), children: [...types.values()].sort(sort) },
    targets("Documents", documents().map(([id, document]) => {
      const label = titleOf(document.title, lang);
      return { target: "document:" + id, label, linkLabel: t("Documents") + " · " + label };
    }).sort(sort)),
    targets("Ordinances", ordinancesInOutline().map(([id, name]) => ({
      target: "ordinance_item:" + id, label: name,
    }))),
    { target: "/account", label: t("Log in / create account") },
  ].filter(item => item.children ? item.children.length : !excluded.has(item.target));
}

function normalizeTarget(value) {
  const target = value.trim();
  if (target.startsWith("/") || /^[a-z][a-z\d+.-]*:/i.test(target)) return target;
  if (/^[^@\s]+@[^@\s]+\.[^@\s]+$/.test(target)) return "mailto:" + target;
  if (/^\+?[\d ().-]+$/.test(target) && /\d/.test(target)) return "tel:" + target.replace(/[ ().-]/g, "");
  return target;
}

function validTarget(target) {
  if (/^(?:page:[0-9a-f-]{36})?#[a-z0-9]+(?:-[a-z0-9]+)*$/.test(target)) return true;
  if (/^(page|widget|placement|document|ordinance_item):[0-9a-f-]{36}$/.test(target)) return true;
  if (/[\u0000-\u001f\\]/.test(target)) return false;
  if (target.startsWith("/") && !target.startsWith("//")) return true;
  try {
    const url = new URL(target);
    return ["http:", "https:", "mailto:", "tel:", "sms:"].includes(url.protocol) && !url.username && !url.password;
  } catch { return false; }
}

function chooseLink(lang, name = "", previous, { image = false, editorialContext, exclude = new Set() } = {}) {
  return dialog(image ? "Link image" : "Choose destination", ({ close, finish }) => {
    const label = input({ value: name, lang, dir: "auto" });
    const search = input({ type: "search" });
    const free = input({ value: previous, spellcheck: "false" });
    const feedback = report();
    const tree = destinationTree(linkDestinations(lang, previous, exclude), {
      element, text: t, previous, locale: data.user.locale,
      onSelect: () => { free.value = ""; feedback.textContent = ""; },
    });
    if (tree.choice()) free.value = "";
    search.addEventListener("input", () => tree.filter(search.value));
    search.addEventListener("keydown", event => { if (event.key === "Enter") event.preventDefault(); });
    free.addEventListener("input", () => { if (free.value) tree.clear(); feedback.textContent = ""; });
    const submit = element("button", { class: "primary", type: "submit" }, t("Save"));
    const form = element("form", { class: "stack", onsubmit: (event) => {
      event.preventDefault();
      const choice = tree.choice();
      const target = normalizeTarget(free.value) || choice?.target || "";
      if (!validTarget(target) || exclude.has(widgetTarget(target) || target)) {
        feedback.textContent = t("Choose an item or enter a valid URL, phone, or email link.");
        return;
      }
      finish({ label: label.value.trim() || choice?.linkLabel || choice?.label || target, href: browserHref(target), target });
    }}, field(image ? "Image link label" : "Link label", label),
      image && text(t("Describe where the image link goes.")),
      element("fieldset", { class: "stack destination-picker" }, element("legend", {}, t("Browse destinations")),
        field("Search linkable items", search), tree.view, tree.current),
      field("Use a URL or contact address", free), row(submit,
        image && previous && button("Remove image link", () => finish({ unlink: true })), close), feedback);
    if (editorialContext) editorialScope(form, editorialContext, true);
    return form;
  });
}

function linkSources() {
  const owners = new Map([...widgetPlacements(), ...calendarSources()].map(widget => [widget.id, widget]));
  const revisions = new Map();
  for (const [kind, key] of [["page", "pages"], ["record", "records"], ["ordinance_item", "ordinance_items"]]) {
    for (const item of data[key]) revisions.set(kind + ":" + item.id, item.revision);
  }
  const source = (kind, id, value, route, extra = {}) => ({
    kind, id, value, route, revision: revisions.get(kind + ":" + id),
    title: titleOf(value.title) || value.slug || t("Untitled page"), ...extra,
  });
  const emergency = data.settings.emergency;
  return [
    ...editorPages().map(([id, page]) => source("page", id, page, "#pages/" + id)),
    ...records().flatMap(([id, record]) => {
      const linkFields = (owners.get(record.widget)?.fields || []).filter(field => field.type === "link").map(field => field.name);
      return linkFields.length ? [source("record", id, record, "#records/" + id, { linkFields })] : [];
    }),
    ...ordinanceItems().filter(([, item]) => owners.has(item.widget))
      .map(([id, item]) => source("ordinance_item", id, item, "#ordinances/" + item.widget + "/" + id)),
    ...(emergency?.active && (!emergency.expires || Date.parse(emergency.expires) > Date.now())
      ? [source("emergency", "site", emergency, "#emergency", { title: t("Active emergency message") })] : []),
  ];
}

function followReplacement(replacements, target) {
  if (!replacements.has(target)) return undefined;
  const seen = new Set();
  while (replacements.has(target)) {
    if (seen.has(target)) throw new Error(t("Choose a destination that will remain on the site."));
    seen.add(target);
    target = replacements.get(target);
  }
  return target;
}

async function planPlacementRemoval(widget, lang, redirects, pageId) {
  const placement = "placement:" + placementId(widget);
  const others = widgetPlacements().filter(other => other.id === widget.id && placementId(other) !== placementId(widget));
  const targets = new Set([placement]);
  if (!others.length) targets.add("widget:" + widget.id);
  const incoming = linkSources().filter(source =>
    linkedTargets(source, target => targets.has(followReplacement(redirects, target) || target) ? null : undefined).found.size);
  if (!incoming.length) return { targets: new Set() };
  await ensureDraft(t("Repair widget links"));
  const allowed = contentPermissions();
  const editable = source => source.kind === "emergency" ? permitted("emergency")
    : allowed("edit_content", source.kind, source.id, source.value);
  const automatic = incoming.every(source => source.kind !== "emergency" && editable(source));
  const draftQuery = "/?draft=" + encodeURIComponent(active);
  const excluded = new Set([...targets, ...redirects.keys()]);
  return dialog("Repair incoming widget links", ({ close, finish }) => {
    const choices = choose([["", t("Select")], ...others.map(other => [
      "placement:" + placementId(other), placementLabel(other, lang),
    ])], "");
    const apply = button("Replace incoming links and remove", () => finish({ targets, target: choices.value }),
      { class: "primary", disabled: true });
    choices.addEventListener("change", () => { apply.disabled = !choices.value; });
    return stack(
      text(t("These links point to the placement you are removing. Choose a replacement or edit the affected links in this change set.")),
      list(incoming.map(source => element("li", { class: "row" },
        element("span", {}, source.title),
        source.kind === "page" && source.id === pageId ? text(t("Edit on this page"))
          : editable(source) ? link(t("Edit in a new tab"), draftQuery + source.route,
            { target: "_blank", rel: "noopener", "aria-label": t("Edit in a new tab") + " · " + source.title })
            : text(t("Requires an editor with access"))))),
      automatic && others.length ? field("Replacement placement", choices) : null,
      !automatic && text(t("Update the affected links before publishing this removal.")),
      row(automatic && others.length && apply,
        automatic && button("Choose another destination", async () => {
          const destination = await chooseLink(lang, "", null, { exclude: excluded });
          if (destination) finish({ targets, target: destination.target });
        }),
        button("Remove and repair links manually", () => finish({ targets })), close));
  });
}

function menuLayout(widget, changed) {
  const dimensions = grid();
  dimensions.classList.add("menu-dimensions");
  const defaultColumns = 3;
  const size = widget.grid || { columns: defaultColumns, rows: Math.max(1, Math.ceil(widget.links.length / defaultColumns)) };
  const layout = choose([["list", t("List")], ["grid", t("Grid")]], widget.grid ? "grid" : "list", {
    onchange: () => {
      if (layout.value === "grid") widget.grid = size;
      else delete widget.grid;
      dimensions.hidden = !widget.grid;
      changed();
    },
  });
  for (const [key, label] of [["columns", "Menu columns"], ["rows", "Menu rows"]]) {
    const control = input({ type: "number", min: 1, step: 1, value: size[key], oninput: () => {
      size[key] = control.valueAsNumber;
      changed();
    } });
    dimensions.append(field(label, control));
  }
  dimensions.hidden = !widget.grid;
  const width = choose([["", t("Standard page width")], ["full", t("Full viewport width")],
    ["centered", t("Centered items")]], widget.width || "", {
    onchange: () => {
      if (width.value) widget.width = width.value;
      else delete widget.width;
      changed();
    },
  });
  const separators = input({ type: "checkbox", checked: widget.separators,
    onchange: () => { widget.separators = separators.checked; changed(); } });
  return stack(grid(field("Menu layout", layout), field("Menu width", width)), dimensions,
    element("label", {}, separators, " " + t("Show | between items")));
}

function linkEditor(links, lang, changed, { icons = false, editHtml, addLabel = "Add link", editorialContext } = {}) {
  const wrapper = stack();
  const refresh = () => { repaint(); changed(); };
  const chooseDestination = (name, target) => chooseLink(lang, name, target, { editorialContext });
  const repaint = () => {
    replace(wrapper, list(links.map((item, index) => {
      const isLink = !item.spacer && !item.html;
      const children = isLink ? item.children || (item.children = []) : [];
      const caption = item.spacer ? t("Flexible spacer") : item.html ? t("HTML menu item") : titleOf(item.label, lang);
      return element("li", { class: "stack" }, row(
        item.html && button("Edit HTML menu item", () => editHtml(item)),
        isLink &&
        button("Edit", async () => {
          const result = await chooseDestination(item.label[lang] || titleOf(item.label), item.target);
          if (result) { item.target = result.target; item.label[lang] = result.label; refresh(); }
        }),
        element("span", {}, caption),
        button("Up", () => { [links[index - 1], links[index]] = [links[index], links[index - 1]]; refresh(); }, { disabled: index === 0 }),
        button("Down", () => { [links[index + 1], links[index]] = [links[index], links[index + 1]]; refresh(); }, { disabled: index + 1 === links.length }),
        button("Remove", () => { links.splice(index, 1); refresh(); })),
      icons && isLink && row(
        item.icon && element("img", { class: "menu-icon", alt: "", src: "/media/" + item.icon.asset }),
        button(item.icon ? "Replace menu icon" : "Add menu icon", async () => {
          const chosen = await assetDialog(lang, { imageOnly: true, menuIcon: true });
          if (chosen) { item.icon = { asset: chosen.asset }; refresh(); }
        }),
        item.icon && button("Remove menu icon", () => { delete item.icon; refresh(); })),
      !isLink ? null : children.length ? linkEditor(children, lang, changed, { icons, editorialContext }) :
        button("Add child link", async () => {
          const result = await chooseDestination();
          if (result) { children.push({ label: { [lang]: result.label }, target: result.target, children: [] }); refresh(); }
        }));
    })), row(button(addLabel, async () => {
      const result = await chooseDestination();
      if (result) { links.push({ label: { [lang]: result.label }, target: result.target, children: [] }); refresh(); }
    }), editHtml && button("Add flexible spacer", () => { links.push({ spacer: "stretch" }); refresh(); }),
    editHtml && button("Add HTML menu item", () => {
      const item = { html: {}, images: [] };
      links.push(item);
      refresh();
      editHtml(item);
    })));
  };
  repaint();
  return wrapper;
}

const fieldTypes = ["text", "long_text", "number", "boolean", "date", "link", "email"];

function fieldEditor(fields, lang, changed) {
  const wrapper = stack();
  const repaint = () => {
    replace(wrapper, fields.map((fieldValue, index) => {
      const name = input({ value: fieldValue.name, oninput: () => { fieldValue.name = name.value; } });
      const type = choose(fieldTypes.map((name) => [name, name.replaceAll("_", " ")]), fieldValue.type, {
        onchange: () => { fieldValue.type = type.value; },
      });
      const required = input({ type: "checkbox", checked: fieldValue.required, onchange: () => { fieldValue.required = required.checked; } });
      return panel(grid(field("Field name", name), localizedField("Field label", fieldValue.label, lang), field("Field type", type)),
        row(element("label", {}, required, " " + t("Required")),
          button("Remove", () => { fields.splice(index, 1); repaint(); changed(); })));
    }), row(button("Add field", () => {
      fields.push({ name: "", label: {}, type: "text", required: false });
      repaint();
      changed();
      wrapper.querySelectorAll("input")[Math.max(0, wrapper.querySelectorAll("input").length - 3)]?.focus();
    })));
  };
  repaint();
  return wrapper;
}

function assetDialog(initialLanguage, { imageOnly = false, original, attachToDraft = true, menuIcon = false, favicon = false, imageSource = false, documentOcr = false, editorialContext } = {}) {
  return dialog(favicon ? "Favicon" : imageOnly ? "Insert image" : "Upload", ({ close, finish }) => {
    let lang = initialLanguage;
    let displayWidth = original?.display_width ?? null;
    let uploaded = original ? {
      asset: original.asset, filename: original.filename,
      mime: original.filename.toLowerCase().endsWith(".pdf") ? "application/pdf" : "image/preview",
    } : null;
    const accessibility = structuredClone(original?.accessibility || { mode: "manual", description: {}, transcription: {} });
    const allowUpload = permitted("upload");
    const file = input({ type: "file", accept: favicon ? ".ico,image/x-icon,image/vnd.microsoft.icon,image/png,image/jpeg,image/webp,image/gif" : imageOnly ? "image/png,image/jpeg,image/webp,image/gif" : "application/pdf,image/png,image/jpeg,image/webp,image/gif" });
    const optimize = input({ type: "checkbox" });
    const optimizeLabel = element("label", { hidden: true }, optimize,
      " " + t("Losslessly optimize as a baseline JPEG with jpegtran. Leave unchecked to keep the file exactly as selected."));
    file.addEventListener("change", async () => {
      const selected = file.files[0];
      optimize.checked = false;
      optimizeLabel.hidden = true;
      if (!selected) return;
      let jpeg = selected.type === "image/jpeg" || /\.(jpe?g|jfif)$/i.test(selected.name);
      try {
        const bytes = new Uint8Array(await selected.slice(0, 3).arrayBuffer());
        jpeg = bytes[0] === 0xff && bytes[1] === 0xd8 && bytes[2] === 0xff;
      } catch { /* Older file APIs can still use the type reported by the picker. */ }
      if (file.files[0] === selected) optimizeLabel.hidden = !jpeg;
    });
    const space = report();
    const refreshSpace = async () => {
      try {
        const { available_bytes: bytes } = await api("/api/uploads/space");
        const [divisor, unit] = bytes >= 1e9 ? [1e9, "gigabyte"] : bytes >= 1e6 ? [1e6, "megabyte"] : [1, "byte"];
        const amount = new Intl.NumberFormat(document.documentElement.lang || "en", {
          style: "unit", unit, maximumFractionDigits: 2,
        }).format(bytes / divisor);
        space.textContent = t("Storage available") + " · " + amount;
      } catch {
        space.textContent = t("Storage space is unavailable.");
      }
    };
    if (allowUpload) refreshSpace();
    const feedback = report();
    const options = stack();
    const queueStatus = report();
    let ocrOptions = {};
    let socket, reconnect, localFile;
    const browserOcr = new AbortController();
    let closed = false;
    let generating = false;
    const connect = () => {
      if (closed || typeof WebSocket === "undefined") return;
      const url = new URL("/api/ocr/updates", location.href);
      url.protocol = url.protocol === "https:" ? "wss:" : "ws:";
      socket = new WebSocket(url);
      socket.addEventListener("message", (event) => {
        const { remaining_pages: pages, average_seconds: average } = JSON.parse(event.data);
        const wait = average == null ? t("Estimating wait") : `${Math.ceil(average * pages)} ${t("seconds (estimated)")}`;
        queueStatus.textContent = pages ? `${t("Server OCR pages remaining")} · ${pages} · ${wait}` : t("Server OCR is available now.");
      });
      socket.addEventListener("close", () => {
        if (!closed) { queueStatus.textContent = t("Reconnecting to the OCR queue…"); reconnect = setTimeout(connect, 1500); }
      });
    };
    if (documentOcr) {
      queueMicrotask(() => options.closest("dialog")?.addEventListener("close", () => {
        closed = true;
        browserOcr.abort();
        clearTimeout(reconnect);
        socket?.close();
      }, { once: true }));
      api("/api/ocr/config").then(config => {
        if (closed) return;
        ocrOptions = config;
        if (config.server) connect();
        repaint();
      }).catch(() => {});
    }
    let extractionMessage = "";
    const upload = button("Upload", () => {});
    upload.addEventListener("click", run(upload, feedback, async () => {
      if (!file.files.length) throw new Error("Choose a file to upload");
      const selected = file.files[0];
      const optimizeSelected = optimize.checked && !optimizeLabel.hidden;
      if (attachToDraft) await ensureDraft(t("File uploads"));
      const query = new URLSearchParams();
      if (attachToDraft) query.set("draft", active);
      if (optimizeSelected) query.set("optimize_jpeg", "true");
      const result = await api("/api/uploads" + (query.size ? "?" + query : ""), { method: "POST", file: selected });
      refreshSpace();
      if (imageOnly && !result.mime.startsWith("image/")) throw new Error("Choose an image file");
      uploaded = { ...result, filename: selected.name };
      localFile = selected;
      displayWidth = null;
      accessibility.mode = menuIcon || favicon || imageSource ? "decorative" : uploaded.mime === "application/pdf" ? "checked" : "manual";
      accessibility.description = {};
      accessibility.transcription = {};
      extractionMessage = "";
      if (uploaded.mime === "application/pdf") {
        try {
          const extracted = await api("/api/uploads/" + uploaded.asset + "/text");
          accessibility.transcription[lang] = extracted.text;
        } catch (error) {
          extractionMessage = error.message;
        }
      }
      repaint();
    }));
    const save = button("Save", () => {}, { class: "primary" });
    save.addEventListener("click", run(save, feedback, async () => {
      if (!uploaded) throw new Error("Upload a file");
      const described = Object.values(accessibility.description).some((value) => value.trim());
      const transcribed = Object.values(accessibility.transcription).some((value) => value.trim());
      if (!["checked", "decorative"].includes(accessibility.mode)) {
        if (uploaded.mime === "application/pdf" && !transcribed) throw new Error("Enter or generate a full transcription");
        if (!described && !transcribed) throw new Error("Enter or generate a description or transcription");
        if (imageOnly && !described) throw new Error("Enter alternative text for the image");
      }
      if (accessibility.mode === "decorative") {
        accessibility.description = {};
        accessibility.transcription = {};
      }
      finish({ ...uploaded, accessibility, display_width: displayWidth });
    }));
    function repaint() {
      options.replaceChildren();
      if (!uploaded) return;
      const pdf = uploaded.mime === "application/pdf";
      options.append(element("p", {}, t("Current file") + " · " + uploaded.filename));
      if (menuIcon || favicon || imageSource) {
        options.append(element("img", { class: imageSource ? "asset-preview" : "menu-icon", src: "/media/" + uploaded.asset, alt: "" }),
          text(t(favicon ? "The browser shows this image beside the page title." : imageSource ? "This source uses the main image description." : "The link label describes this icon.")));
        return;
      }
      if (!pdf) {
        const preview = element("img", {
          src: "/media/" + uploaded.asset,
          alt: titleOf(accessibility.description, lang) || t("Uploaded image preview"),
        });
        options.append(element("div", { class: "asset-sizing-preview" },
          imageSizer(preview, displayWidth, (width) => { displayWidth = width; }, t).frame));
      }
      const items = [
        pdf ? ["checked", t("Verified accessible PDF")] : ["decorative", t("Mark decorative")],
        ["manual", t("Manual description or transcription")],
      ];
      if (provider || accessibility.mode === "ai") items.push(["ai", t("Generate AI draft")]);
      const mode = choose(items, accessibility.mode, { onchange: () => { accessibility.mode = mode.value; repaint(); } });
      options.append(field("Accessibility treatment", mode));
      const languagePicker = localeControl(lang, (next) => { lang = next; repaint(); });
      if (languagePicker) options.append(languagePicker);
      if (accessibility.mode === "checked") {
        options.append(text("Confirm that the PDF has a sensible reading order and accessible headings, tables, and form fields where applicable."));
        if (extractionMessage) options.append(text(extractionMessage));
        const extract = button("Extract embedded text for search", () => {});
        extract.addEventListener("click", run(extract, feedback, async () => {
          const result = await api("/api/uploads/" + uploaded.asset + "/text");
          accessibility.transcription[lang] = result.text;
          repaint();
          announce("Extracted text is ready for review");
        }));
        options.append(row(extract));
      }
      if (documentOcr) {
        const panel = element("fieldset", { class: "stack" }, element("legend", {}, t("Generate a transcript")));
        const make = (name, description, available, generate) => {
          const note = text(t(description) + (available ? "" : " " + t("This option is unavailable.")));
          note.id = crypto.randomUUID();
          const control = button(name, () => {}, { disabled: !available || generating, "aria-describedby": note.id });
          control.addEventListener("click", run(control, feedback, async () => {
            const asset = uploaded.asset;
            const language = lang;
            generating = true;
            for (const button of panel.querySelectorAll("button")) button.disabled = true;
            save.disabled = true;
            try {
              const text = await generate(asset, language);
              if (closed || uploaded?.asset !== asset) return;
              if (!text?.trim()) throw new Error(t("No readable text was found."));
              accessibility.transcription[language] = text;
              accessibility.mode = "manual";
              announce(t("Transcript draft is ready for review"));
            } finally {
              generating = false;
              save.disabled = false;
              if (!closed) repaint();
            }
          }));
          panel.append(stack(control, note));
        };
        make("PP-OCRv6 Medium · browser", "Fast after model download. Free and runs on this device.", ocrOptions.browser, async asset => {
          feedback.textContent = t("Preparing browser OCR…");
          const file = localFile || await fetch(`/media/${asset}`, { credentials: "same-origin", signal: browserOcr.signal }).then(response => {
            if (!response.ok) throw new Error(t("Could not read the uploaded document."));
            return response.blob();
          });
          const { transcribe } = await import("/assets/ocr/browser.js");
          return transcribe(file, (done, total) => { feedback.textContent = `${t("Pages processed")} · ${done}/${total}`; }, browserOcr.signal);
        });
        make("PaddleOCR-VL-1.8 · server", "Medium speed. Free to use. Uses the shared queue and handles complex page layouts.", ocrOptions.server, async asset => {
          const key = `muni-ocr-${asset}`;
          let jobId = sessionStorage.getItem(key);
          let result;
          if (jobId) {
            try {
              result = await api(`/api/ocr/jobs/${jobId}`);
            } catch (error) {
              if (error.status !== 404) throw error;
              sessionStorage.removeItem(key);
              jobId = null;
            }
          }
          if (!jobId) {
            const job = await api("/api/ocr/jobs", { method: "POST", value: { asset } });
            jobId = job.id;
            sessionStorage.setItem(key, jobId);
            const wait = job.estimated_wait_seconds == null ? "" : ` · ${Math.ceil(job.estimated_wait_seconds)} ${t("seconds (estimated)")}`;
            feedback.textContent = `${t("Pages ahead of your job")} · ${job.pages_ahead}${wait}`;
          }
          while (!closed) {
            result ??= await api(`/api/ocr/jobs/${jobId}`);
            if (result.error || result.text != null) {
              sessionStorage.removeItem(key);
              await api(`/api/ocr/jobs/${jobId}`, { method: "DELETE" }).catch(() => {});
              if (result.error) throw new Error(result.error);
              return result.text;
            }
            if (result.remaining < result.total) feedback.textContent = `${t("Pages processed")} · ${result.total - result.remaining}/${result.total}`;
            result = null;
            await new Promise(resolve => setTimeout(resolve, 900));
          }
          return "";
        });
        make("Integrated AI", "Slower. Uses the configured provider and may use your AI budget. Useful for difficult layouts.", Boolean(provider), async (asset, language) => {
          const result = await api("/api/ai", { method: "POST", value: { provider, task: "describe", asset, language, transcribe: true } });
          if (!closed && uploaded?.asset === asset) accessibility.description[language] = result.description;
          return result.transcription;
        });
        if (ocrOptions.server) panel.append(queueStatus);
        options.append(panel);
      } else if (accessibility.mode === "ai" && provider) {
        const ai = button("Generate AI draft", () => {});
        ai.addEventListener("click", run(ai, feedback, async () => {
          const result = await api("/api/ai", { method: "POST", value: {
            provider, task: "describe", asset: uploaded.asset, language: lang, transcribe: !imageOnly,
          } });
          accessibility.description[lang] = result.description;
          accessibility.transcription[lang] = result.transcription;
          repaint();
          announce("AI accessibility draft is ready for review");
        }));
        options.append(row(ai));
      }
      if (accessibility.mode !== "decorative") {
        if (!pdf) options.append(localizedField("Description", accessibility.description, lang),
          text(t("Describe what the image conveys. Use transcription for the words shown in the image. You can provide both.")));
        options.append(localizedField("Transcription", accessibility.transcription, lang, { multiline: true }));
      }
    }
    repaint();
    const contents = stack(allowUpload ? [space, field("Choose a file", file), optimizeLabel, row(upload)] : null, options, row(save, close), feedback);
    if (editorialContext) editorialScope(contents, () => ({ ...editorialContext, language: lang }));
    return contents;
  });
}

function documentIndex(box) {
  const viewers = widgets().filter((widget) => widget.type === "documents");
  const allowed = contentPermissions();
  const feedback = report();
  const chooseViewer = choose([["", "All document viewers"], ...viewers.map((item) => [item.id, titleOf(item.title) || t("Document viewer")])], "");
  const items = list();
  const search = input({ type: "search" });
  const repaint = () => {
    const query = search.value.toLowerCase();
    const matching = documents().filter(([, value]) =>
      (!chooseViewer.value || value.viewers.includes(chooseViewer.value))
      && (!query || Object.values(value.title).concat(Object.values(value.accessibility.transcription || {})).some((text) => text.toLowerCase().includes(query))));
    items.replaceChildren(...matching.map(([id, value]) => element("li", { class: "row space" },
      element("span", {}, titleOf(value.title), value.date ? " · " + value.date : ""),
      row(allowed("edit_content", "document", id, value) ? button("Edit", () => documentDialog(id, value)) : null,
        withdrawButton(allowed, "document", id, value, feedback)))));
    if (!items.children.length) items.append(element("li", {}, "No documents"));
  };
  search.addEventListener("input", repaint);
  chooseViewer.addEventListener("change", repaint);
  repaint();
  box.append(heading("Documents", viewers.length ? null : "Add a Document Viewer to a page to organize a document collection.",
    permitted("upload") && viewers.some(({ id }) => allowed("edit_content", "document", "", { viewers: [id] }))
      ? button("New document", () => documentDialog(crypto.randomUUID(), null), { class: "primary" }) : null));
  box.append(panel(grid(field("Document viewers", chooseViewer), field("Search", search)), items, feedback));
}

async function transcriptSuggestions(box) {
  const feedback = report();
  const entries = list();
  const refresh = async () => {
    try {
      const suggestions = await api("/api/transcript-suggestions");
      replace(entries, suggestions.map(item => {
        const resolve = (action, label) => {
          const control = button(label, () => {});
          control.addEventListener("click", run(control, feedback, async () => {
            await api(`/api/transcript-suggestions/${item.id}/${action}`, { method: "POST" });
            await refresh();
          }));
          return control;
        };
        const current = documents().find(([id]) => id === item.document)?.[1];
        return element("li", { class: "stack" }, element("h2", {}, item.title),
          text(item.conflict ? t("The published transcript has changed.") : item.lang),
          element("details", {}, element("summary", {}, t("Compare transcripts")),
            element("h3", {}, t("Current published transcript")), element("pre", { class: "review-code" }, item.current),
            element("h3", {}, t("Proposed transcript")), element("pre", { class: "review-code" }, item.text)),
          row(current && !item.conflict && !item.published && button("Review in document editor", () => documentDialog(item.document, current, item)),
            item.published && resolve("accept", "Mark accepted"), resolve("decline", "Decline")));
      }));
      if (!suggestions.length) entries.append(element("li", {}, t("No transcript suggestions await review.")));
    } catch (error) { feedback.textContent = error.message; }
  };
  box.append(heading("Transcript suggestions"), entries, feedback);
  await refresh();
}

async function documentDialog(id, current, suggestion) {
  const doc = structuredClone(current || { title: {}, date: "", language: settings().default_language,
    viewers: [], asset: "", filename: "", accessibility: { mode: "manual", description: {}, transcription: {} } });
  const allowed = contentPermissions();
  let lang = suggestion?.lang || settings().default_language;
  if (suggestion) {
    if ((doc.accessibility.transcription[lang] || "") !== suggestion.current) {
      announce(t("The working transcript has changed. Review it before applying this suggestion."));
      return;
    }
    doc.accessibility.transcription[lang] = suggestion.text;
  }
  await dialog(current ? "Edit document" : "New document", ({ close, finish }) => {
    const wrapper = stack();
    const reference = { kind: "document", target: id };
    const keepDocument = trackWorkingValue(wrapper, () => ({ ...reference, language: lang }), () => doc);
    wrapper.addEventListener("input", keepDocument);
    wrapper.addEventListener("change", (event) => {
      if (event.target.type === "checkbox" || event.target.tagName === "SELECT") keepDocument();
    });
    const feedback = report();
    const save = button("Save to change set", () => {}, { class: "primary" });
    save.addEventListener("click", run(save, feedback, async () => {
      await saveEdits([{kind:"document",target:id,value:doc}], titleOf(doc.title) || "Document edits");
      finish(true);
      render();
    }));
    const repaint = () => {
      const date = input({ type: "date", value: doc.date, oninput: () => { doc.date = date.value; } });
      const availableLanguages = [...new Set([...languages(), doc.language].filter(Boolean))];
      const documentLanguage = choose([["", t("Infer from readable text")],
        ...availableLanguages.map((option) => [option, option])], doc.language || "",
        { disabled: Object.keys(doc.translations || {}).length > 0 });
      documentLanguage.addEventListener("change", () => {
        if (documentLanguage.value) doc.language = documentLanguage.value;
        else delete doc.language;
      });
      const list = element("fieldset", {}, element("legend", {}, t("Document viewers")));
      for (const viewer of widgets().filter((widget) => widget.type === "documents")) {
        const check = input({ type: "checkbox", checked: doc.viewers.includes(viewer.id),
          disabled: !allowed("edit_content", "document", id, { viewers: [viewer.id] }) });
        check.addEventListener("change", () => {
          doc.viewers = doc.viewers.filter((id) => id !== viewer.id);
          if (check.checked) doc.viewers.push(viewer.id);
        });
        list.append(element("label", {}, check, " " + (titleOf(viewer.title) || t("Document viewer"))));
      }
      replace(wrapper,
        localeControl(lang, (next) => { lang = next; repaint(); }),
        grid(localizedField("Document title", doc.title, lang), field("Date", date),
          field("Language of the file", documentLanguage)), list,
        row(doc.asset ? link(doc.filename, "/media/" + doc.asset) : null,
          button(doc.asset ? "Edit file and accessibility" : "Upload", async () => {
            const chosen = await assetDialog(lang, { original: doc.asset ? doc : null, documentOcr: true, editorialContext: reference });
            if (chosen) {
              doc.asset = chosen.asset;
              doc.filename = chosen.filename;
              doc.accessibility = chosen.accessibility;
              doc.display_width = chosen.display_width;
              repaint();
              keepDocument();
            }
          })),
        row(save, close), feedback);
    };
    repaint();
    return wrapper;
  });
}

const ordinanceWidgets = () => widgets().filter((widget) => widget.type === "ordinances");

function ordinanceOutline(entries) {
  const items = new Map(entries);
  const groups = new Map();
  for (const [id, item] of items) {
    if (!groups.has(item.parent)) groups.set(item.parent, []);
    groups.get(item.parent).push(id);
  }
  const children = (parent) => groups.get(parent) || [];
  const positions = new Map();
  for (const siblings of groups.values()) {
    siblings.sort((a, b) => items.get(a).position - items.get(b).position || a.localeCompare(b, "en"));
    for (const [index, id] of siblings.entries()) positions.set(id, index + 1);
  }
  const path = (id) => {
    const ancestors = [];
    const seen = new Set();
    while (items.has(id) && !seen.has(id)) {
      seen.add(id);
      ancestors.push(id);
      id = items.get(id).parent;
    }
    return ancestors.reverse();
  };
  const caption = (id) => {
    const number = path(id).map((entry) => positions.get(entry)).join(".");
    const name = titleOf(items.get(id).title);
    return t("Section") + " " + number + (name ? ". " + name : "");
  };
  const ordered = () => {
    const pending = children(null).slice().reverse();
    const result = [];
    while (pending.length) {
      const id = pending.pop();
      result.push(id);
      for (const child of children(id).slice().reverse()) pending.push(child);
    }
    return result;
  };
  return { items, children, path, caption, ordered };
}

function ordinancesInOutline() {
  const entries = ordinanceItems();
  return ordinanceWidgets().flatMap((widget) => {
    const outline = ordinanceOutline(entries.filter(([, value]) => value.widget === widget.id));
    return outline.ordered().map((id) => [id, titleOf(widget.title) + " · " + outline.caption(id)]);
  });
}

function ordinanceIndex(box, widgetId, sectionId) {
  const collections = ordinanceWidgets();
  const widget = collections.find((item) => item.id === widgetId) || collections[0];
  if (!widget) {
    box.append(heading("Ordinances"), text(t("Add an Ordinances widget to a page.")));
    return;
  }
  const base = "#ordinances/" + widget.id;
  const select = choose(collections.map((widget) => [widget.id, titleOf(widget.title) || t("Ordinances")]),
    widget.id, { onchange: () => { location.hash = "ordinances/" + select.value; } });
  const outline = ordinanceOutline(ordinanceItems().filter(([, item]) => item.widget === widget.id));
  const allowed = contentPermissions();
  const canEdit = (id) => allowed("edit_content", "ordinance_item", id, { widget: widget.id });
  const parent = outline.items.has(sectionId) ? sectionId : null;
  const siblings = outline.children(parent);
  const feedback = report();
  const items = list();
  const edit = (id, item) => ordinanceDialog(id, item, widget, parent, outline);
  const breadcrumb = element("ol", {}, element("li", {}, link(titleOf(widget.title) || t("Ordinances"), base)));
  for (const id of outline.path(parent)) {
    breadcrumb.append(element("li", {}, link(outline.caption(id), base + "/" + id,
      { "aria-current": id === parent ? "page" : null })));
  }
  const reorder = (id, index, delta) => {
    const action = button(delta < 0 ? "Up" : "Down", () => {}, {
      "aria-label": t(delta < 0 ? "Up" : "Down") + " " + outline.caption(id),
      disabled: index + delta < 0 || index + delta >= siblings.length || !canEdit(siblings[index + delta]),
    });
    action.addEventListener("click", run(action, feedback, async () => {
      const next = siblings.slice();
      [next[index], next[index + delta]] = [next[index + delta], next[index]];
      await saveEdits(ordinancePositions(next, outline.items), t("Ordinance edits"));
      render();
      document.getElementById("ordinance-edit-" + id)?.focus();
    }));
    return action;
  };
  for (const [index, id] of siblings.entries()) {
    items.append(element("li", { class: "row space" },
      link(outline.caption(id), base + "/" + id),
      row(canEdit(id) ? [
        button("Edit", () => edit(id, outline.items.get(id)), {
          id: "ordinance-edit-" + id, "aria-label": t("Edit") + " " + outline.caption(id),
        }),
        reorder(id, index, -1), reorder(id, index, 1),
      ] : null, outline.children(id).length ? null : withdrawButton(allowed, "ordinance_item", id, outline.items.get(id), feedback))));
  }
  box.append(heading("Ordinances"), panel(field("Ordinances widget", select),
    element("nav", { class: "ordinance-contents", "aria-label": t("Ordinance contents") }, breadcrumb),
    element("h2", { tabindex: -1, id: "ordinance-section-heading" }, parent ? outline.caption(parent) : t("Sections")),
    row(parent && canEdit(parent) ? button("Edit section", () => edit(parent, outline.items.get(parent))) : null,
      canEdit("") ? button(parent ? "Add subsection or line item" : "Add section", () => edit(crypto.randomUUID(), null), { class: "primary" }) : null),
    items.children.length ? items : text(t("No ordinance items.")), feedback));
}

function ordinancePositions(ids, items) {
  return ids.flatMap((id, index) => {
    const item = items.get(id);
    const position = index + 1;
    return item.position === position ? [] : [{ kind: "ordinance_item", target: id, value: { ...item, position } }];
  });
}

async function ordinanceDialog(id, existing, widget, parent, outline) {
  const item = structuredClone(existing || { widget: widget.id, parent, position: 0, title: {}, html: {} });
  let lang = settings().default_language;
  let editor;
  const changed = await dialog(existing ? "Edit ordinance item" : "New ordinance item", ({ close, finish }) => {
    const controls = stack();
    const reference = { kind: "ordinance_item", target: id };
    const keepOrdinance = trackWorkingValue(controls, () => ({ ...reference, language: lang }), () => item);
    controls.addEventListener("input", (event) => {
      if (!event.target.closest(".composer")) keepOrdinance();
    });
    const feedback = report();
    feedback.tabIndex = -1;
    const save = button("Save to change set", () => {}, { class: "primary" });
    const saveItem = async (edits) => {
      await saveEdits(edits, t("Ordinance edits"));
      finish(true);
    };
    save.addEventListener("click", run(save, feedback, async () => {
      if (existing && item.parent === existing.parent) {
        await saveItem([{ kind: "ordinance_item", target: id, value: item }]);
      } else {
        const siblings = outline.children(item.parent);
        const items = new Map(outline.items).set(id, { ...item, position: 0 });
        await saveItem(ordinancePositions([...siblings, id], items));
      }
    }));
    const parents = choose([
      ["", t("Top-level section")],
      ...outline.ordered().filter((entry) => !outline.path(entry).includes(id)).map((entry) => [entry, outline.caption(entry)]),
    ], item.parent || "", { onchange: () => { item.parent = parents.value || null; keepOrdinance(); } });
    const remove = existing && outline.children(id).length === 0 ? button("Stage removal", () => {}) : null;
    remove?.addEventListener("click", run(remove, feedback, () => saveItem([{ kind: "ordinance_item", target: id, value: null }])));
    const repaint = () => {
      const surface = stack();
      const mount = () => {
        editor?.destroy();
        const content = element("div");
        surface.replaceChildren(content);
        const trace = editorialScope(content, () => ({ ...reference, language: lang, editor: "Legal text" }), true);
        editor = compose(content, {
          legal: true, compact: phoneLayout.matches, label: t("Legal text"), chooseColumnWidth: columnWidth,
          html: item.html[lang], change: (html) => { item.html[lang] = html; keepOrdinance(); },
          editorial: trace.steps, editorialDescription: trace.description, editorialActive: editorial.mode()?.enabled,
          chooseLink: (name, target, options) => chooseLink(lang, name, target, { ...options, editorialContext: trace.scope }), text: t,
        });
      };
      const other = Object.entries(item.html).find(([locale, html]) => locale !== lang && html.trim());
      const translate = provider && other && languages().length > 1 ? button("Translate with AI", () => {}) : null;
      translate?.addEventListener("click", run(translate, feedback, async () => {
        const target = lang;
        const result = await api("/api/ai", { method: "POST", value: {
          provider, task: "translate", source: other[0], target, text: other[1], html: true,
        } });
        item.html[target] = result.text;
        editorial.record({ ...reference, language: target, draft: active || undefined }, { type: "translation", html: result.text });
        keepOrdinance();
        if (surface.isConnected) { mount(); editor.focus(); }
      }));
      replace(controls, localeControl(lang, (next) => { lang = next; repaint(); }),
        grid(field("Parent section", parents), localizedField("Heading (optional)", item.title, lang)),
        surface, translate, row(save, close, remove), feedback);
      mount();
    };
    repaint();
    return controls;
  });
  editor?.destroy();
  if (changed) {
    render();
    document.getElementById("ordinance-section-heading")?.focus();
  }
}

function calendarSources() {
  const { calendars, calendar_fields } = settings();
  return Object.entries(calendars || {}).map(([id, title]) =>
    ({ id, title, fields: calendar_fields || [], type: "calendar" }));
}

function recordIndex(box, editId) {
  const viewers = widgets().filter(widget => widget.type === "records" ||
    (widget.type === "calendar" && !widget.calendar_sources?.length));
  viewers.push(...calendarSources());
  const allowed = contentPermissions();
  const feedback = report();
  const selected = choose([["", "All record widgets"], ...viewers.map((item) => [item.id, titleOf(item.title) || t(kinds[item.type])])], "");
  const items = list();
  const repaint = () => {
    items.replaceChildren(...records().filter(([, value]) => !selected.value || value.widget === selected.value)
      .map(([id, value]) => element("li", { class: "row space" }, element("span", {},
        settings().calendars?.[value.widget] ? [value.date, value.occurred_time, titleOf(settings().calendars[value.widget]), titleOf(value.title)].filter(Boolean).join(" · ") : titleOf(value.title)),
        row(allowed("edit_content", "record", id, value) ? button("Edit", () => recordDialog(id, value, viewers)) : null,
          withdrawButton(allowed, "record", id, value, feedback)))));
    if (!items.children.length) items.append(element("li", {}, "No records"));
  };
  const canAdd = viewers.filter(({ id }) => allowed("edit_content", "record", "", { widget: id }));
  selected.addEventListener("change", repaint);
  repaint();
  box.append(heading("Records", viewers.length ? null : "Add a Record Viewer or Calendar to a page to publish records.",
    canAdd.length ? button("New record", () => recordDialog(crypto.randomUUID(), null, canAdd,
      canAdd.some(({ id }) => id === selected.value) ? selected.value : ""), { class: "primary" }) : null));
  box.append(panel(field("Record viewer", selected), items, feedback));
  const requested = editId && records().find(([id]) => id === editId)?.[1];
  if (requested && allowed("edit_content", "record", editId, requested)) {
    window.history.replaceState(null, "", "#records");
    recordDialog(editId, requested, viewers);
  }
}

function recordDialog(id, existing, viewers, target) {
  const allowed = contentPermissions();
  viewers = viewers.filter(({ id: widget }) => allowed("edit_content", "record", id, { widget }));
  const record = structuredClone(existing || { title: {}, date: "", widget: target || viewers[0]?.id || "", fields: {} });
  let lang = settings().default_language;
  return dialog(existing ? "Edit record" : "New record", ({ close, finish }) => {
    const controls = stack();
    const keepRecord = trackWorkingValue(controls, () => ({ kind: "record", target: id, language: lang }), () => record);
    controls.addEventListener("input", keepRecord);
    controls.addEventListener("change", (event) => {
      if (event.target.tagName === "SELECT" || event.target.type === "checkbox") keepRecord();
    });
    const feedback = report();
    const save = button("Save to change set", () => {}, { class: "primary" });
    save.addEventListener("click", run(save, feedback, async () => {
      for (const control of controls.querySelectorAll('input[type="date"], input[type="time"]')) {
        if (!control.reportValidity()) return;
      }
      await saveEdits([{ kind: "record", target: id, value: record }], titleOf(record.title) || "Record edits");
      finish(true);
      render();
    }));
    const repaint = () => {
      const select = choose(viewers.map((widget) => [widget.id, titleOf(widget.title) || t(kinds[widget.type])]), record.widget);
      select.addEventListener("change", () => {
        const shared = settings().calendars || {};
        if (!shared[record.widget] || !shared[select.value]) record.fields = {};
        record.widget = select.value;
        if (viewers.find((widget) => widget.id === record.widget)?.type !== "calendar") delete record.cancelled;
        repaint();
      });
      const date = input({ value: record.date, type: "date", oninput: () => { record.date = date.value; } });
      const viewer = viewers.find((widget) => widget.id === record.widget);
      const time = input({ value: record.occurred_time || "", type: "time", step: 1 });
      time.addEventListener("input", () => {
        if (time.value) record.occurred_time = time.value;
        else delete record.occurred_time;
      });
      const timeRequired = viewer?.type === "records" && (!existing || !!existing.occurred_time);
      date.required = timeRequired || viewer?.type === "calendar" || !!record.occurred_time;
      time.required = timeRequired;
      const cancelled = viewer?.type === "calendar" ? input({ type: "checkbox", checked: record.cancelled,
        onchange: () => { record.cancelled = cancelled.checked; keepRecord(); } }) : null;
      const fields = (viewer?.fields || []).map((spec) => {
        const current = record.fields[spec.name];
        if (["text", "long_text"].includes(spec.type) && (languages().length > 1 || current && typeof current === "object")) {
          const translations = current && typeof current === "object" ? current
            : current ? { [settings().default_language]: current } : {};
          if (current !== undefined) record.fields[spec.name] = translations;
          const control = localizedField(titleOf(spec.label, lang), translations, lang, { multiline: spec.type === "long_text" });
          control.addEventListener("input", () => { record.fields[spec.name] = translations; });
          return control;
        }
        const value = spec.type === "long_text" ? area(current || "") : input({
          type: ({ boolean: "checkbox", number: "number", date: "date", email: "email" })[spec.type] || "text",
          value: current ?? "", checked: spec.type === "boolean" && current === true,
          step: spec.type === "number" ? "any" : null,
        });
        value.addEventListener("input", () => {
          record.fields[spec.name] = spec.type === "boolean" ? value.checked : spec.type === "number" && value.value ? Number(value.value) : value.value;
        });
        if (spec.type === "link") {
          return row(field(titleOf(spec.label, lang), value), button("Choose destination", async () => {
            const destination = await chooseLink(lang, "", value.value);
            if (destination) {
              value.value = destination.target;
              record.fields[spec.name] = destination.target;
              keepRecord();
            }
          }));
        }
        return spec.type === "boolean" ? element("label", {}, value, " " + titleOf(spec.label, lang)) : field(titleOf(spec.label, lang), value);
      });
      replace(controls, localeControl(lang, (next) => { lang = next; repaint(); }),
        grid(localizedField("Record title", record.title, lang), field("Record viewer", select),
          field(viewer?.type === "calendar" ? "Date" : "Date occurred", date),
          field(viewer?.type === "calendar" ? "Local time" : "Local time occurred", time)),
        cancelled && element("label", {}, cancelled, " " + t("This meeting is cancelled")),
        grid(fields), row(save, close), feedback);
    };
    repaint();
    return controls;
  });
}

function changeIndex(box) {
  box.append(heading("Change sets", null, editingAllowed() ? button("Create change set", async () => {
    const id = await newChange();
    if (id) { await useDraft(id); location.hash = "changes/" + id; }
  }, { class: "primary" }) : null));
  box.append(panel(list(data.drafts.slice().sort((a, b) => b.value.updated.localeCompare(a.value.updated)).map(({ id, value }) =>
    element("li", { class: "row space" }, link(value.title, "#changes/" + id),
      element("span", { class: "muted" }, value.status + " · " + value.author))))));
}

async function openChanges(box, id, epoch) {
  try {
    const current = await api("/api/drafts/" + id);
    if (epoch !== routeEpoch) return;
    const draft = current.draft.value;
    const own = draft.author === data.user.id;
    const feedback = report();
    const controls = [];
    function action(name, command, primary = false) {
      const control = button(name, () => {}, { class: primary ? "primary" : null });
      control.addEventListener("click", run(control, feedback, async () => {
        if (command === "discard") {
          const confirmed = await dialog("Discard change set", ({ close, finish }) =>
            stack(text(t("Remove this change set from the active queue?")), row(
              button("Discard", () => finish(true), { class: "primary" }), close)));
          if (!confirmed) return;
        }
        await flushWorkingHistory();
        await api("/api/drafts/" + id + "/" + command, { method: "POST" });
        await refresh();
        render();
        announce(t(name) + " ✓");
      }));
      controls.push(control);
    }
    if (draft.status === "open" && own) {
      if (permitted("submit")) action("Submit for approval", "submit", true);
      if (active !== id && editingAllowed()) controls.push(button("Select", () => useDraft(id)));
    }
    if (draft.status === "submitted" && (own || current.can_review)) action("Reopen", "reopen");
    if (own && ["open", "submitted"].includes(draft.status)) action("Discard change set", "discard");
    if (["open", "submitted"].includes(draft.status)) controls.push(previewLink(id));
    if (current.has_history) {
      controls.push(link(t("Download working history"), "/api/drafts/" + id + "/history"));
    }
    if (current.can_review && (!data.settings.independent_approval || !own)) {
      action("Approve and publish", "approve", true);
    }
    box.append(heading(draft.title, draft.status + " · " + draft.author, link(t("Change sets"), "#changes")), row(controls), feedback);
    const details = list(current.edits.map((item) => {
      const title = item.value?.hostname || titleOf(item.value?.title || item.value?.name) || item.target;
      const conflict = current.conflicts?.find(({kind, target}) => kind === item.kind && target === item.target);
      const published = conflict ? conflict.published : ({
        page: data.pages, document: data.documents, record: data.records, ordinance_item: data.ordinance_items, virtual_host: data.virtual_hosts,
      })[item.kind]?.find((entry) => entry.id === item.target)?.value;
      const choices = conflict ? [true, false].map((keep) => {
        const control = button(keep ? "Keep my draft" : "Use published version", () => {});
        control.addEventListener("click", run(control, feedback, async () => {
          await api("/api/drafts/" + id + "/resolve", { method: "POST", value: {
            kind: item.kind, target: item.target, draft_revision: current.draft.revision,
            published_revision: conflict.published_revision, keep_draft: keep,
          } });
          await refresh();
          render();
        }));
        return control;
      }) : null;
      return element("li", {}, element("h2", {}, title),
        element("p", {}, item.kind + " · " + (item.value === null ? "Removal" : item.base === null ? "Addition" : "Update")),
        conflict ? element("p", { class: "error" }, t("The published version changed after this edit began.")) : null,
        element("details", { open: !!conflict }, element("summary", {}, t("Review submitted changes")),
          grid(published ? element("section", {}, element("h3", {}, "Published"), element("pre", { class: "review-code" }, JSON.stringify(published, null, 2))) : null,
            element("section", {}, element("h3", {}, "Proposed"), element("pre", { class: "review-code" }, JSON.stringify(item.value, null, 2)))),
          choices ? row(choices) : null));
    }));
    box.append(panel(details));
  } catch (error) {
    if (epoch === routeEpoch) box.append(element("p", { role: "alert" }, error.message));
  }
}

const providerNames = { codex: "Codex / OpenAI", claude: "Claude", grok: "Grok" };

function assistant(box) {
  const setup = canConnectAI() ? link(t("AI connections"), "#ai-connections") : null;
  box.append(heading("AI assistant", null, setup));
  if (!data.providers.length || !editingAllowed()) {
    box.append(panel(text(t(!data.providers.length ? "No configured AI provider is available to this account." : "Permission to edit a change set is required to run the agent."))));
    return;
  }
  const model = providerControl();
  const prompt = area("", { rows: 6, placeholder: t("Describe the work you want the agent to do.") });
  const activity = list();
  const review = row();
  const feedback = report();
  const stop = button("Stop agent", () => agentRun?.abort(), { disabled: true });
  const start = button("Run agent", () => {}, { class: "primary" });
  start.addEventListener("click", run(start, feedback, async () => {
    const instruction = prompt.value.trim();
    if (!instruction) throw new Error(t("Describe the work you want the agent to do."));
    const controller = new AbortController();
    agentRun = controller;
    stop.disabled = false;
    let draftId;
    activity.replaceChildren();
    review.replaceChildren();
    const selectedProvider = provider;
    try {
      await ensureDraft(t("AI-assisted edits"));
      draftId = active;
      let expected = selection.draft.revision;
      const history = [];
      review.append(link(t("Review change set"), "#changes/" + draftId));
      while (!controller.signal.aborted) {
        if (active !== draftId) throw new Error(t("The active change set changed."));
        const result = await api("/api/ai/agent", { method: "POST", signal: controller.signal, value: {
          provider: selectedProvider, draft: draftId, expected, instruction, history,
        } });
        if (result.summary) {
          activity.append(element("li", {}, result.summary));
          announce(result.summary);
        }
        if (result.status === "finished") break;
        expected = result.revision;
        history.push(result.receipt);
      }
    } catch (error) {
      if (!controller.signal.aborted) throw error;
    } finally {
      if (controller.signal.aborted && activity.isConnected) {
        activity.append(element("li", {}, t("Agent stopped.")));
      }
      if (agentRun === controller) agentRun = undefined;
      stop.disabled = true;
      if (draftId && box.isConnected) {
        try {
          await refresh();
          if (box.isConnected) document.querySelector(".draft-tools")?.replaceWith(draftTools());
        } catch (error) {
          announce(error.message);
        }
      }
    }
  }));
  box.append(panel(text(t("The agent inspects site content and stages edits in your change set for review.")),
    model, field("What should change?", prompt), row(start, stop), feedback, activity, review));
}

async function aiConnections(box, epoch) {
  box.append(heading("AI connections", null, link(t("AI assistant"), "#assist")));
  if (!canConnectAI()) {
    box.append(text(t("This account does not have permission to manage AI connections.")));
    return;
  }
  const body = stack();
  const feedback = report();
  box.append(feedback, body);
  const scopes = permitted("ai_connections") ? choose([
    ["shared", t("Municipal AI connections")], ["personal", t("My AI connections")],
  ], "shared") : null;
  if (scopes) box.insertBefore(field("Connection scope", scopes), body);
  async function load() {
    const scope = scopes?.value || "personal";
    const path = scope === "shared" ? "/api/ai/connections" : "/api/ai/personal-connections";
    const connections = await api(path);
    if (epoch !== routeEpoch || (scopes?.value || "personal") !== scope) return;
    replace(body, connections.map((connection) => {
      const { provider: name, model, source } = connection;
      const modelInput = input({ value: model || "", required: true, spellcheck: "false", autocomplete: "off" });
      const token = input({ type: "password", autocomplete: "new-password", required: source === "unconfigured" });
      const messages = report();
      const save = element("button", { type: "submit", class: "primary" }, t("Save connection"));
      const submit = run(save, messages, async () => {
        await api(path, { method: "PUT", value: { provider: name, model: modelInput.value, token: token.value } });
        token.value = "";
        await refresh();
        await load();
        announce(t("AI connection saved."));
      });
      const test = button("Test connection", () => {}, { disabled: !model });
      test.addEventListener("click", run(test, messages, async () => {
        await api(path + "/" + name + "/test", { method: "POST" });
        announce(t("AI connection verified."));
      }));
      const disconnect = button("Remove saved connection", () => {});
      disconnect.addEventListener("click", run(disconnect, messages, async () => {
        await api(path + "/" + name, { method: "DELETE" });
        await refresh();
        await load();
        announce(t("Saved AI connection removed."));
      }));
      const state = { saved: "Saved connection", environment: "Configured on the server", unconfigured: "Disconnected" };
      return panel(element("h2", {}, providerNames[name]), text(t(state[source])), providerSignIn(name),
        element("form", { class: "stack", onsubmit: (event) => { event.preventDefault(); submit(); } },
          grid(field("Model ID", modelInput), field(source === "unconfigured" ? "API key" : "Replacement API key", token)),
          row(save, test, source === "saved" ? disconnect : null), messages));
    }));
  }
  scopes?.addEventListener("change", () => { load().catch((error) => { feedback.textContent = error.message; }); });
  try { await load(); }
  catch (error) { feedback.classList.add("error"); feedback.textContent = error.message; }
}

function canConnectAI() {
  return ["ai_connections", "use_codex", "use_claude", "use_grok"].some((permission) => permitted(permission));
}

function providerSignIn(provider) {
  const guides = {
    codex: ["OpenAI Platform", "https://platform.openai.com/api-keys", "https://developers.openai.com/api/docs/quickstart"],
    claude: ["Claude Console", "https://platform.claude.com/keys/api-keys", "https://platform.claude.com/docs/en/get-api-key"],
    grok: ["Grok API Console", "https://console.x.ai/", "https://docs.grok.com/developers/quickstart"],
  };
  const [name, consoleUrl, guide] = guides[provider];
  const newTab = { target: "_blank", rel: "noopener noreferrer" };
  return element("details", {}, element("summary", {}, t("Connect your work account")),
    element("ol", {},
      element("li", {}, link(t("Sign in at") + " " + name, consoleUrl, newTab)),
      element("li", {}, t("Select your municipal project or workspace and create an API key.")),
      element("li", {}, t("Enter the API key and an approved model ID here, then save and test the connection."))),
    provider === "codex" ? text(t("Use an OpenAI Platform API key for Sovereignty. Codex and ChatGPT Work sign-ins open separately.")) : null,
    link(t("Provider connection guide"), guide, newTab));
}

function providerControl() {
  const select = choose(data.providers.map((value) => [value, providerNames[value]]), provider, {
    onchange: () => { provider = select.value; sessionStorage.setItem("muni-provider", provider); },
  });
  return field("AI provider", select);
}

function requestIndex(box) {
  const labels = { feature: "Feature request", support: "Technical support", admin_work: "Admin work" };
  const permissions = { feature: "feature_request", support: "support_request", admin_work: "private_request" };
  const available = Object.fromEntries(Object.entries(labels).filter(([kind]) => permitted(permissions[kind])));
  box.append(heading("Requests", "Goblin Reactor", Object.keys(available).length
    ? button("New request", () => requestDialog(available), { class: "primary" }) : null));
  box.append(panel(list(data.requests.slice().sort((a, b) => b.value.time.localeCompare(a.value.time)).map(({ id, value }) => {
    const feedback = report();
    const close = button("Close", () => {});
    close.addEventListener("click", run(close, feedback, async () => {
      await api("/api/requests/" + id + "/close", { method: "POST" });
      await refresh();
      render();
    }));
    return element("li", { class: "stack" },
      element("h2", {}, value.title),
      text(t(labels[value.kind]) + " · " + value.visibility + " · " + value.status),
      value.body_html ? requestBody(value.body_html) : element("p", {}, value.body),
      value.attachments?.length ? list(value.attachments.map((file) => element("li", {},
        link(file.filename, "/api/requests/" + id + "/attachments/" + file.id)))) : null,
      value.url ? link("View public issue", value.url) : null,
      value.delivery_error ? element("p", { class: "error" }, value.delivery_error + " Reference " + id) : null,
      value.visibility === "private" && value.status === "open" && permitted("manage_requests") ? row(close, feedback) : null);
  }))));
  if (data.submissions.length) box.append(panel(element("h2", {}, t("Form submissions")),
    list(data.submissions.map(({ id, value }) => element("li", {}, element("details", {},
      element("summary", {}, value.time + " · " + (titleOf(widgets().find((widget) => widget.id === value.widget)?.title) || id)),
      element("pre", { class: "review-code" }, JSON.stringify(value.values, null, 2))))))));
}

function requestBody(html) {
  const body = element("div", { class: "widget-rich" });
  body.innerHTML = html;
  return body;
}

function requestDialog(labels) {
  const id = crypto.randomUUID();
  return dialog("Requests", ({ close, finish }) => {
    const kind = choose(Object.entries(labels).map(([id, label]) => [id, t(label)]), labels.support ? "support" : Object.keys(labels)[0]);
    const title = input({ required: true });
    const body = element("div");
    const attachments = input({ type: "file", multiple: true });
    let details = "";
    const feedback = report();
    const actions = row();
    const preview = stack();
    const editor = compose(body, {
      html: "", label: t("Request details"), compact: phoneLayout.matches,
      text: t,
      change: (html) => { details = html; preview.replaceChildren(); },
    });
    queueMicrotask(() => body.closest("dialog")?.addEventListener("close", () => editor.destroy(), { once: true }));
    const update = () => {
      replace(preview, );
      const isPrivate = kind.value === "admin_work";
      const next = button(isPrivate ? "Submit private request" : "Preview public issue", () => {}, { class: "primary" });
      next.addEventListener("click", () => {
        if (!title.reportValidity()) return;
        if (!requestBody(details).textContent.trim()) {
          feedback.textContent = t("Enter a request title and details");
          body.querySelector("[contenteditable]")?.focus();
          return;
        }
        const files = Array.from(attachments.files);
        const value = { id, kind: kind.value, title: title.value, body: "", body_html: details, public_confirmed: !isPrivate };
        const complete = async () => {
          if (files.length) {
            const metadata = { ...value, attachments: files.map(({ name, size }) => ({ filename: name, size })) };
            const file = new Blob([JSON.stringify(metadata), "\n", ...files]);
            await api("/api/requests/with-attachments", { method: "POST", file });
          } else {
            await api("/api/requests", { method: "POST", value });
          }
          await refresh();
          finish(true);
          render();
        };
        if (isPrivate) run(next, feedback, complete)();
        else {
          const publish = button("File public issue", () => {}, { class: "primary" });
          publish.addEventListener("click", run(publish, feedback, complete));
          replace(preview, panel(element("h3", {}, t("Preview public issue")),
            element("p", {}, (value.kind === "feature" ? "Feature request: " : "Technical support: ") + value.title),
            requestBody(details),
            files.length ? element("p", {}, t("These attachments will be publicly downloadable.")) : null,
            files.length ? list(files.map((file) => element("li", {}, file.name))) : null,
            row(publish)));
          publish.focus();
        }
      });
      actions.replaceChildren(next, close);
    };
    kind.addEventListener("change", update);
    title.addEventListener("input", () => preview.replaceChildren());
    attachments.addEventListener("change", () => preview.replaceChildren());
    update();
    return stack(field("Select a type", kind), field("Title", title), body, field("Attachments", attachments), actions, preview, feedback);
  });
}

function colorFeedback(sample, feedback, foreground, background) {
  const ratio = contrast(foreground, background);
  sample.style.color = foreground;
  sample.style.backgroundColor = background;
  feedback.classList.toggle("error", ratio < 4.5);
  feedback.textContent = t("Contrast") + " " + (Math.floor(ratio * 100) / 100).toFixed(2) + ":1 · "
    + t(ratio < 4.5 ? "Requires at least 4.5:1" : "Meets 4.5:1");
  return ratio >= 4.5;
}

function colorPairInputs(foreground, background, disabled = false) {
  const ink = input({ type: "color", value: foreground, disabled });
  const paper = input({ type: "color", value: background, disabled });
  return { ink, paper, fields: [field("Text color", ink), field("Background color", paper)] };
}

function textColor(existing, pageBackground, {
  foreground, pair = false, menu = false, inheritPair = "Use page colors", title = "Text color",
} = {}) {
  return dialog(title, ({ close, finish }) => {
    const palette = settings().design_language?.palette ?? defaultPalette;
    const match = palette.findIndex(({ foreground, background }) =>
      foreground === existing?.foreground && background === existing?.background);
    const inherited = pair ? inheritPair : menu ? "Use menu text color" : "Use page text color";
    const select = choose([["inherit", t(inherited)], ["custom", t("Custom colors")],
      ...palette.map(({ name }, index) => [String(index), t(name)])],
    match >= 0 ? String(match) : existing ? "custom" : "inherit");
    const defaultInk = foreground || pageInk(pageBackground);
    const { ink, paper, fields } = colorPairInputs(
      existing?.foreground || defaultInk, existing?.background || pageBackground);
    const inheritBackground = input({ type: "checkbox", checked: !pair && !existing?.background });
    const sample = element("p", { class: "color-sample" }, t("Sample text"));
    const feedback = report();
    const background = () => inheritBackground.checked ? pageBackground : paper.value;
    const apply = button("Apply", () => {
      if (select.value === "inherit") finish({ foreground: null, background: null });
      else finish({ foreground: ink.value, background: inheritBackground.checked ? null : paper.value });
    }, { class: "primary" });
    const paint = () => {
      apply.disabled = !colorFeedback(sample, feedback, ink.value, background());
    };
    select.addEventListener("change", () => {
      if (select.value === "inherit") {
        ink.value = defaultInk;
        paper.value = pageBackground;
        inheritBackground.checked = !pair;
      } else if (select.value !== "custom") {
        const { foreground, background } = palette[Number(select.value)];
        ink.value = foreground;
        paper.value = background;
        inheritBackground.checked = false;
      }
      paint();
    });
    const useCustom = () => { select.value = "custom"; paint(); };
    ink.addEventListener("input", useCustom);
    paper.addEventListener("input", () => {
      inheritBackground.checked = false;
      useCustom();
    });
    inheritBackground.addEventListener("change", () => {
      if (inheritBackground.checked) paper.value = pageBackground;
      useCustom();
    });
    paint();
    return stack(field("Color pair", select), grid(fields),
      !pair && element("label", {}, inheritBackground, " " + t(menu ? "Use menu background" : "Use page background")),
      sample, feedback, row(apply, close));
  });
}

function pageBackground(page) {
  return dialog("Page background", ({ close, finish }) => {
    const custom = input({ type: "color", value: page.background || defaultBackground });
    const sample = element("p", { class: "color-sample" }, t("Sample text"));
    const feedback = report();
    const issue = report();
    const apply = button("Apply", () => finish({ value: custom.value }), { class: "primary" });
    const reset = button("Use default background", () => finish({ value: null }));
    const paint = () => {
      colorFeedback(sample, feedback, pageInk(custom.value), custom.value);
      const conflicting = pageContrastIssue(page, custom.value);
      apply.disabled = Boolean(conflicting);
      reset.disabled = Boolean(pageContrastIssue(page, defaultBackground));
      issue.textContent = conflicting ? t("Change this text color before applying the background") + " " + conflicting : "";
      issue.classList.toggle("error", Boolean(conflicting));
    };
    custom.addEventListener("input", paint);
    paint();
    return stack(field("Custom page background", custom), sample, feedback, issue, row(apply, reset, close));
  });
}

function columnWidth(current, minimum) {
  return dialog("Column width", ({ close, finish }) => {
    const width = input({ type: "number", step: 1, min: minimum, max: 4294967295, required: true, value: current });
    return element("form", { class: "stack", onsubmit: (event) => {
      event.preventDefault();
      if (width.reportValidity()) finish(Number(width.value));
    } }, field("Column width (pixels)", width), row(element("button", { class: "primary" }, t("Apply")), close));
  });
}

function designLanguage(box) {
  const current = structuredClone(settings());
  const palette = structuredClone(current.design_language?.palette ?? defaultPalette);
  const fonts = structuredClone(current.design_language?.fonts ?? {});
  const editable = permitted("design_language");
  const design={...current.design_language,palette,fonts};
  const theme=choose([["municipal","Municipal"],["sovereignty","Sovereignty"]],design.sovereignty?"sovereignty":"municipal",{disabled:!editable});
  const themeOptions=stack();
  const themeColors={navy:"#182f49",night:"#102338",paper:"#f8f5ec",ink:"#202926",red:"#983b35",pine:"#304f40",gold:"#a4864c",rule:"#c6c1b2",parchment:"#efeadd"};
  function paintTheme(){
    replace(themeOptions,design.sovereignty?grid(Object.entries(themeColors).map(([key,color])=>{
      const picker=input({type:"color",disabled:!editable,value:design.theme_colors?.[key]||color,oninput:()=>{
        (design.theme_colors||={})[key]=picker.value;keepPalette();
      }});
      return field(key,picker);
    })):null);
  }
  theme.onchange=()=>{design.sovereignty=theme.value==="sovereignty";paintTheme();keepPalette();};
  paintTheme();
  const pairs = stack();
  const feedback = report();
  const keepPalette = trackWorkingValue(pairs, () => ({ kind: "settings", target: "site", editor: "Design Language" }),
    () => ({ design_language: design }));
  const save = button("Save to change set", () => {}, { class: "primary" });
  save.addEventListener("click", run(save, feedback, async () => {
    current.design_language = design;
    await saveEdits([{ kind: "settings", target: "site", value: current }], t("Design Language"));
    document.querySelector(".draft-tools")?.replaceWith(draftTools());
  }));
  const validate = () => {
    save.disabled = palette.some(({ foreground, background }) => contrast(foreground, background) < 4.5);
  };
  const paint = () => {
    pairs.replaceChildren();
    for (const pair of palette) {
      const name = input({ value: pair.name, disabled: !editable, oninput: () => { pair.name = name.value; keepPalette(); } });
      const { ink, paper, fields } = colorPairInputs(pair.foreground, pair.background, !editable);
      const sample = element("p", { class: "color-sample" }, t("Sample text"));
      const ratio = report();
      const update = () => {
        pair.foreground = ink.value;
        pair.background = paper.value;
        colorFeedback(sample, ratio, pair.foreground, pair.background);
        validate();
      };
      for (const control of [ink, paper]) {
        control.addEventListener("input", () => { update(); keepPalette(); });
      }
      update();
      pairs.append(element("fieldset", { class: "stack" }, element("legend", {}, t("Color pair")),
        grid(field("Pair name", name), fields),
        row(sample, ratio, editable ? button("Remove", () => { palette.splice(palette.indexOf(pair), 1); paint(); keepPalette(); }) : null)));
    }
    validate();
  };
  paint();
  const fontSamples = new Map();
  const paintFonts = () => {
    for (const [kind, sample] of fontSamples) paintFontSample(sample, fonts[kind] || fonts.site);
  };
  const fontSettings = Object.entries({site: "Site default font", ...kinds}).map(([kind, label]) => {
    const control = fontControl(fonts[kind], kind === "site" ? "System default" : "Use site default", (value) => {
      if (value) fonts[kind] = value;
      else delete fonts[kind];
      paintFonts();
      keepPalette();
    });
    control.disabled = !editable;
    const sample = text(t("Sample text"));
    fontSamples.set(kind, sample);
    return row(field(label, control), sample);
  });
  paintFonts();
  box.append(heading("Design Language"), panel(field("Site theme",theme),themeOptions), panel(element("h2", {}, t("Fonts")), grid(fontSettings)),
    panel(element("h2", {}, t("Colors")), pairs, editable ? row(
    button("Add color pair", () => {
      palette.push({ name: "", foreground: "#172d24", background: defaultBackground });
      paint();
      keepPalette();
      pairs.querySelector("fieldset:last-child input")?.focus();
    }), save, feedback) : null));
}

const siteFonts = [
  ["system_sans", "System sans serif"], ["system_serif", "System serif"], ["system_mono", "System monospace"],
];
const formerFontNames = new Map([
  ["ibm_plex_sans", "IBM Plex Sans"], ["ibm_plex_mono", "IBM Plex Mono"], ["noto_sans", "Noto Sans"],
]);
const requestedFonts = new Set();
const googleFamily = (font) => font?.google || formerFontNames.get(font);

function paintFontSample(sample, font) {
  const family = googleFamily(font);
  sample.dataset.siteFont = family ? "google" : font || "system_sans";
  if (!family) {
    sample.style.removeProperty("--google-font");
    return;
  }
  sample.style.setProperty("--google-font", JSON.stringify(family));
  if (!requestedFonts.has(family)) {
    const css = new URL("https://fonts.googleapis.com/css2");
    css.search = new URLSearchParams({ family, display: "swap" });
    document.head.append(element("link", { rel: "stylesheet", href: css.href, referrerpolicy: "no-referrer" }));
    requestedFonts.add(family);
  }
}

function chooseGoogleFont(current) {
  return dialog("Choose a Google font", ({ close, finish }) => {
    const families = element("datalist", { id: crypto.randomUUID() });
    const help = element("p", { id: crypto.randomUUID() }, t("Search by font family or enter a name from Google Fonts."));
    const name = input({ value: googleFamily(current), list: families.id, required: true, "aria-describedby": help.id });
    const form = element("form", { class: "stack" }, field("Font family", name), families, help,
      element("a", { href: "https://fonts.google.com/", target: "_blank", rel: "noopener noreferrer" }, t("Browse on Google Fonts")),
      row(element("button", { type: "submit", class: "primary" }, t("Use font")), close));
    form.addEventListener("submit", (event) => {
      event.preventDefault();
      const family = name.value.trim();
      if (!/\p{L}/u.test(family) || !/^[\p{L}\p{N}\p{M} .+&'-]+$/u.test(family)) {
        name.setCustomValidity(t("Enter a Google Fonts family name."));
        name.reportValidity();
        return;
      }
      finish({ google: family });
    });
    name.addEventListener("input", () => name.setCustomValidity(""));
    api("/api/design/google-fonts").then(({ families: choices }) => {
      const options = document.createDocumentFragment();
      for (const family of choices) options.append(new Option(family, family));
      families.replaceChildren(options);
    }).catch(() => {}); // Manual family entry remains available.
    return form;
  });
}

function fontControl(current, inherited, changed) {
  const control = choose([], "");
  const paint = () => {
    const family = googleFamily(current);
    const options = [["", t(inherited)], ...siteFonts.map(([id, name]) => [id, t(name)])];
    if (family) options.push(["google", family]);
    options.push(["browse-google", t("Choose a Google font")]);
    control.replaceChildren(...options.map(([id, name]) => new Option(name, id)));
    control.value = family ? "google" : current || "";
  };
  paint();
  control.addEventListener("change", async () => {
    if (control.value === "browse-google") {
      paint();
      const chosen = await chooseGoogleFont(current);
      if (!chosen || !control.isConnected) return;
      current = chosen;
      paint();
    } else {
      if (control.value === "google") return;
      current = control.value;
    }
    changed(current);
  });
  return control;
}

async function emergencySettings(box, presetsMode, epoch) {
  const title = presetsMode ? "Emergency presets" : "Emergency";
  box.append(heading(title, null, link(t(presetsMode ? "Emergency" : "Emergency presets"),
    presetsMode ? "#emergency" : "#emergency-presets")));
  if (!permitted("emergency")) {
    box.append(text(t("This account cannot manage emergencies.")));
    return;
  }
  const feedback = report();
  box.append(feedback);
  let state;
  try { state = await api("/api/emergency"); }
  catch (error) { feedback.textContent = error.message; return; }
  if (epoch !== routeEpoch) return;

  const refreshEmergency = async () => { await refresh(); render(); };
  const execute = (label, action, primary = false) => {
    const control = button(label, () => {}, { class: primary ? "primary" : null });
    control.addEventListener("click", run(control, feedback, action));
    return control;
  };
  const publish = (value) => api("/api/emergency", { method: "PUT", value });
  if (presetsMode) {
    box.append(panel(
      execute("Create emergency preset", () => editEmergency({ id: crypto.randomUUID(), name: "" }, feedback)),
      list(state.presets.map((preset) => element("li", { class: "row space" },
        element("span", {}, preset.name), row(
          execute("Edit", () => editEmergency(preset, feedback)),
          execute("Remove", async () => {
            const confirmed = await dialog("Remove emergency preset", ({ close, finish }) =>
              row(button("Remove", () => finish(true)), close));
            if (!confirmed) return;
            await api("/api/emergency/presets/" + preset.id, { method: "DELETE" }); await refreshEmergency();
          })))))));
    return;
  }
  box.append(panel(text(t(state.message?.active ? "An emergency is active on the public site." : "There is no active emergency on the public site.")),
    state.message?.active ? element("h2", {}, titleOf(state.message.title)) : null,
    row(execute("Write a custom alert", () => editEmergency({ message: state.message }, feedback), true),
      state.message?.active ? execute("End emergency", async () => { await publish({ action: "end" }); await refreshEmergency(); }) : null)));
  if (state.presets.length) {
    const alerts = state.presets.map((preset) => element("li", { class: "row space" }, element("span", {}, preset.name),
      execute(t("Publish alert now") + " · " + preset.name, async () => {
        await publish({ action: "preset", id: preset.id }); await refreshEmergency();
      }, true)));
    box.append(panel(element("h2", {}, t("Emergency presets")), list(alerts)));
  }

  async function editEmergency(entry, feedback) {
    const message = structuredClone(entry.message || { active: true, title: {}, summary: {}, html: {}, images: [] });
    if (!message.active || entry.id) delete message.expires;
    const cap = message.cap ||= {};
    cap.area ||= {};
    const editors = [];
    try {
      const saved = await dialog(entry.id ? "Emergency preset" : "Custom emergency alert", ({ close, finish }) => {
        let lang = data.settings.default_language;
        const name = entry.id ? input({ value: entry.name, required: true }) : null;
        const controls = stack();
        const disposable = () => { for (const editor of editors.splice(0)) editor.destroy(); };
        const paint = () => {
          disposable();
          replace(controls, localeControl(lang, (next) => { lang = next; paint(); }),
            grid(localizedField("Emergency title", message.title, lang),
              localizedField("Short description for the ribbon", message.summary, lang)),
            localizedField("Affected area", cap.area, lang),
            richEditor(message, lang, editors, defaultBackground, () => {}, "Emergency message", false, null,
              { kind: "emergency", target: entry.id || "site" }));
        };
        editorialScope(controls, () => ({ kind: "emergency", target: entry.id || "site", language: lang }));
        paint();
        const levels = [
          ["urgency", "Urgency", ["Unknown", "Immediate", "Expected", "Future", "Past"]],
          ["severity", "Severity", ["Unknown", "Extreme", "Severe", "Moderate", "Minor"]],
          ["certainty", "Certainty", ["Unknown", "Observed", "Likely", "Possible", "Unlikely"]],
        ].map(([key, label, choices]) => {
          const control = choose(choices.map((value) => [value, t(value)]), cap[key] || "Unknown", {
            onchange: () => { cap[key] = control.value; },
          });
          return field(label, control);
        });
        const polygon = area(cap.polygon || "", { rows: 2, oninput: () => { cap.polygon = polygon.value.trim() || null; } });
        const current = message.expires && new Date(message.expires);
        const expires = entry.id ? null : input({ type: "datetime-local", step: 1,
          value: current ? new Date(current.getTime() - current.getTimezoneOffset() * 60000).toISOString().slice(0, 19) : "",
        });
        const localFeedback = report();
        const save = button(entry.id ? "Save emergency preset" : "Publish alert now", () => {}, { class: "primary" });
        save.addEventListener("click", run(save, localFeedback, async () => {
          if (name && !name.reportValidity()) return;
          if (expires) {
            if (!expires.reportValidity()) return;
            message.expires = expires.value ? new Date(expires.value).toISOString() : null;
          }
          if (entry.id) await api("/api/emergency/presets", { method: "PUT", value: { id: entry.id, name: name.value, message } });
          else await publish({ action: "publish", message });
          finish(true);
        }));
        return stack(name ? field("Preset name", name) : null, controls, grid(levels),
          field("Affected area polygon (optional)", polygon),
          text(t("Use latitude,longitude pairs separated by spaces. Repeat the first pair to close the polygon.")),
          expires && field("Expires (your local time)", expires), row(save, close), localFeedback);
      });
      if (saved) await refreshEmergency();
    } catch (error) {
      feedback.textContent = error.message;
    } finally {
      for (const editor of editors) editor.destroy();
    }
  }
}

function faviconField(current, changed) {
  const box = element("fieldset");
  const update = (asset) => {
    if (asset) current.favicon = { asset };
    else delete current.favicon;
    changed?.();
    paint();
    box.querySelector("button")?.focus();
  };
  const paint = () => replace(box,
    element("legend", {}, t("Favicon")),
    row(current.favicon
      ? element("img", { class: "menu-icon", src: "/media/" + current.favicon.asset, alt: t("Current favicon") })
      : text(t("No favicon")),
      permitted("upload") && button(current.favicon ? "Replace favicon" : "Upload favicon", async () => {
        const chosen = await assetDialog(settings().default_language, { imageOnly: true, favicon: true });
        if (chosen) update(chosen.asset);
      }),
      current.favicon && button("Remove favicon", () => update(null))),
    text(t("Choose a square PNG or ICO. Leave this empty to show no site icon.")));
  paint();
  return box;
}

function virtualHostSettings() {
  const choices = pages().map(([id, page]) => [id, titleOf(page.title) + " · /pages/" + page.slug]);
  const labels = new Map(choices);
  const edit = (id, host) => dialog(host ? "Edit virtual host" : "Create virtual host", ({ close, finish }) => {
    const current = structuredClone(host || {});
    const hostname = input({ required: true, value: host?.hostname, placeholder: "library.example.gov", spellcheck: "false", autocapitalize: "none" });
    const home = choose([["", t("Select a page")], ...choices], host?.home || "", { required: true });
    const feedback = report();
    const save = element("button", { class: "primary" }, t("Save to change set"));
    const submit = run(save, feedback, async () => {
      await saveEdits([{ kind: "virtual_host", target: id, value: { ...current, hostname: hostname.value.trim(), home: home.value } }], t("Virtual hosts"));
      finish(true);
      render();
    });
    return element("form", { class: "stack", onsubmit: (event) => { event.preventDefault(); submit(); } },
      field("Hostname", hostname), field("Home page", home), faviconField(current),
      text(t("Creating a virtual host does not create DNS records. Point the hostname to this server separately.")),
      row(save, close), feedback);
  });
  const remove = (id, host) => dialog("Remove virtual host", ({ close, finish }) => {
    const feedback = report();
    const confirm = button("Stage withdrawal", () => {});
    confirm.addEventListener("click", run(confirm, feedback, async () => {
      await saveEdits([{ kind: "virtual_host", target: id, value: null }], t("Remove virtual host"));
      finish(true);
      render();
    }));
    return stack(element("p", {}, host.hostname), text(t("The home page and shared content will remain available.")), row(confirm, close), feedback);
  });
  const hosts = virtualHosts();
  const published = new Set(data.virtual_hosts.map(({ id }) => id));
  return panel(element("h2", {}, t("Virtual hosts")),
    text(t("Each hostname can open a different home page. All hosts share pages, widgets, downloads and public history.")),
    list(element("li", {}, element("strong", {}, new URL(data.origin).hostname), " · ", labels.get(settings().home)),
      hosts.map(([id, host]) => element("li", { class: "row space" },
        element("span", {}, element("strong", {}, host.hostname), " · ", labels.get(host.home)),
        row(active && link(t("Preview site in new window"), "/changeset/" + active + "/hosts/" + id + "/", { target: "_blank", rel: "noopener" }),
          button("Edit", () => edit(id, host), { "aria-label": t("Edit") + " " + host.hostname }),
          published.has(id) && button("Remove", () => remove(id, host), { "aria-label": t("Remove") + " " + host.hostname }))))),
    row(button("Create virtual host", () => edit(crypto.randomUUID()))));
}

function siteSettings(box) {
  const current = structuredClone(settings());
  let lang = current.default_language;
  box.append(heading("Settings"));
  if (permitted("emergency")) box.append(link(t("Emergency presets"), "#emergency-presets"));
  const locale = choose([["en", "English"], ["es", "Español"]], data.user.locale);
  const feedback = report();
  const saveInterface = button("Save", () => {});
  saveInterface.addEventListener("click", run(saveInterface, feedback, async () => {
    await api("/api/locale", { method: "PUT", value: { language: locale.value } });
    await refresh();
    render();
  }));
  box.append(panel(element("h2", {}, t("Admin language")), row(field("Admin language", locale), saveInterface), feedback,
    data.providers.length ? providerControl() : null));
  const siteEditable = permitted("site_settings");
  const approvalEditable = permitted("approval_policy");
  const metadataEditable = permitted("working_metadata");
  if (siteEditable || approvalEditable || metadataEditable) {
    const publicationSettings = stack();
    const keepSettings = trackWorkingValue(publicationSettings, () => ({ kind: "settings", target: "site", language: lang }), () => current);
    box.append(panel(publicationSettings));
    const siteFeedback = report();
    const names = new Intl.DisplayNames([data.user.locale], { type: "language" });
    const languageName = (code) => {
      try { return names.of(code) || code; } catch { return code; }
    };
    const options = [...new Set(["en","es","fr","ar","bn","de","el","fa","gu","he","hi","ht","it","ja","km","ko","lo","ne","nl","pl","pt","ro","ru","so","sw","ta","th","tl","tr","uk","ur","vi","zh-hans","zh-hant", ...current.languages])]
      .sort((a, b) => languageName(a).localeCompare(languageName(b), data.user.locale));
    const checkboxes = options.map((code) => [code, input({ type: "checkbox", checked: current.languages.includes(code) })]);
    const languageLabel = ([code, checkbox]) => element("label", {}, checkbox, " " + languageName(code));
    const languageGrid = element("div", { class: "language-options" }, checkboxes.map(languageLabel));
    const extraLanguage = input({ spellcheck: "false", pattern: "[A-Za-z]{2,8}(-[A-Za-z0-9]{1,8})*", required: true });
    const publication = element("fieldset", {}, element("legend", {}, t("Publication languages")), languageGrid,
      element("details", {}, element("summary", {}, t("Add another language")), row(
        field("Language code", extraLanguage), button("Add language", () => {
          if (!extraLanguage.reportValidity()) return;
          const code = extraLanguage.value.toLowerCase();
          let entry = checkboxes.find(([existing]) => existing === code);
          if (!entry) {
            entry = [code, input({ type: "checkbox" })];
            checkboxes.push(entry);
            languageGrid.append(languageLabel(entry));
          }
          entry[1].checked = true;
          entry[1].dispatchEvent(new Event("input", { bubbles: true }));
          entry[1].focus();
        }))));
    const defaultLanguage = choose([], "");
    const syncDefault = (preferred) => {
      const checked = checkboxes.filter(([, checkbox]) => checkbox.checked).map(([code]) => code);
      defaultLanguage.replaceChildren(...checked.map((code) => new Option(languageName(code), code)));
      defaultLanguage.value = checked.includes(preferred) ? preferred : checked[0] || "";
      return checked;
    };
    syncDefault(current.default_language);
    const home = choose(pages().map(([id, page]) => [id, titleOf(page.title)]), current.home || "");
    const copyright = input({ type: "checkbox", checked: current.copyright_notice });
    const timeZoneHelp = element("p", { id: "calendar-time-zone-help", class: "muted" }, t("Enter an IANA time zone such as America/New_York. With no time zone, calendar apps interpret event times in their own local zone."));
    const timeZone = input({ value: current.calendar_time_zone, spellcheck: "false", "aria-describedby": timeZoneHelp.id });
    const approval = input({ type: "checkbox", checked: current.independent_approval });
    const metadataHelp = element("p", { id: "metadata-policy", class: "muted" }, t("Providence keeps a private history of working revisions, uploads, and discarded change sets. The author and staff with working-history permission can download it."));
    const metadata = input({ type: "checkbox", checked: current.save_metadata, "aria-describedby": metadataHelp.id });
    const save = button("Save to change set", () => {}, { class: "primary" });
    const readFields = () => {
      if (siteEditable) {
        current.languages = syncDefault(defaultLanguage.value);
        current.default_language = defaultLanguage.value;
        current.home = home.value || null;
        current.copyright_notice = copyright.checked;
        current.calendar_time_zone = timeZone.value.trim() || null;
      }
      if (approvalEditable) current.independent_approval = approval.checked;
      if (metadataEditable) current.save_metadata = metadata.checked;
    };
    publicationSettings.addEventListener("input", () => { readFields(); keepSettings(); });
    save.addEventListener("click", run(save, siteFeedback, async () => {
      readFields();
      await saveEdits([{ kind: "settings", target: "site", value: current }], "Website settings");
      render();
    }));
    const repaint = () => replace(publicationSettings, siteEditable ? [
      publication, field("Default language", defaultLanguage),
      localeControl(lang, (next) => { lang = next; repaint(); }),
      localizedField("Site name", current.name, lang), field("Home page", home), faviconField(current, keepSettings),
      field("Calendar time zone", timeZone), timeZoneHelp,
      element("fieldset", {}, element("legend", {}, t("Shared calendars")),
        text(t("Create calendars here, enter events in Records, then select calendars in each calendar widget. All shared calendars use the same event fields.")),
        Object.values(current.calendars || {}).map(name => localizedField("Calendar name", name, lang)),
        button("Add calendar", () => {
          (current.calendars ||= {})[crypto.randomUUID()] = {};
          repaint();
          keepSettings();
        }),
        fieldEditor(current.calendar_fields ||= [], lang, keepSettings)),
      element("label", {}, copyright, " " + t("Show a copyright notice in the footer")),
    ] : null, approvalEditable ? element("label", {}, approval, " " + t("Use a different approver")) : null, metadataEditable ? [
      element("label", {}, metadata, " " + t("Providence")), metadataHelp,
    ] : null, row(save), siteFeedback);
    repaint();
  }
  if (siteEditable) box.append(virtualHostSettings());
  if (permitted("editorial_provenance")) {
    const feedback = report();
    const modeLabel = () => editorial.mode()?.enabled ? "Turn off Full Editorial Provenance" : "Turn on Full Editorial Provenance";
    const toggle = button(modeLabel(), () => {}, { "data-provenance-toggle": "", disabled: !data.public_signing });
    toggle.addEventListener("click", run(toggle, feedback, async () => {
      const previous = editorial.mode();
      const enabled = !previous.enabled;
      if (!await dialog(modeLabel(), ({ close, finish }) => stack(
        text(t(enabled ? provenanceWarning : "Turning off Full Editorial Provenance stops new collection and records the change in the public witness log. Earlier records remain available to witnesses.")),
        row(button(enabled ? "I understand. Turn on" : "Turn off Full Editorial Provenance", () => finish(true), { class: "primary" }), close)
      ))) return;
      await editorial.flush();
      const next = await api("/api/provenance", { method: "PUT", value: { enabled, expected: previous.epoch } });
      editorial.setMode(next);
    }));
    box.append(panel(element("h2", {}, t("Full Editorial Provenance")),
      text(t("Full Editorial Provenance sends edits in public-content editors and staged content changes to the signed witness log. The log records when collection starts and stops.")),
      text(t(provenanceWarning)),
      !data.public_signing && text(t("Public signing must be configured to use Full Editorial Provenance.")),
      row(toggle), feedback));
  }
  if (data.user.admin) box.append(panel(element("h2", {}, t("Staff accounts")),
    list(data.accounts.map((account) => element("li", { class: "row space" },
      element("span", {}, account.name + " · " + account.id + " · " + (data.roles.find(({ id }) => id === account.role)?.name || account.role)),
      button("Edit", () => newAccount(account), { "aria-label": t("Edit account") + " " + account.name })))),
    row(button("Create account", () => newAccount()), link(t("Staff roles"), "#roles"))));
}

function newAccount(existing = null) {
  return dialog(existing ? "Edit account" : "Create account", ({ close, finish }) => {
    const username = input({ required: true, value: existing?.id, disabled: Boolean(existing) });
    const name = input({ required: true, value: existing?.name });
    const attribution = input({ value: existing?.public_attribution, autocomplete: "off" });
    const password = input({ type: "password", autocomplete: "new-password", required: !existing });
    const role = choose(data.roles.map(({ id, name }) => [id, t(name)]), existing?.role || "editor");
    const overrides = permissionEditor(existing?.permission_overrides || []);
    const custom = element("details", {}, element("summary", {}, t("Individual permission overrides")),
      text(t("A denial applies even when the employee’s role grants access.")), overrides.view);
    const showOverrides = () => {
      custom.hidden = role.value === "owner";
      overrides.view.inert = custom.hidden;
      overrides.view.disabled = custom.hidden;
    };
    showOverrides();
    role.addEventListener("change", showOverrides);
    const feedback = report();
    const save = element("button", { class: "primary" }, t(existing ? "Save" : "Create"));
    const handle = run(save, feedback, async () => {
      await api(existing ? "/api/accounts/" + existing.id : "/api/accounts", { method: existing ? "PUT" : "POST", value: {
        username: username.value, name: name.value, password: password.value, role: role.value, public_attribution: attribution.value,
        permission_overrides: role.value === "owner" ? [] : overrides.value(),
      } });
      await refresh();
      finish(true);
      render();
      document.getElementById("main")?.focus();
      announce(t("Account saved."));
    });
    return element("form", { class: "stack", onsubmit: (event) => { event.preventDefault(); handle(); } },
      field("Username", username), field("Name", name), field("Public attribution (optional)", attribution),
      field("Password", password), field("Role", role), custom, row(save, close), feedback);
  });
}

const resourceKinds = [
  ["page", "Pages"], ["document", "Documents"], ["record", "Records"], ["ordinance_item", "Ordinances"],
];
const resourceLists = { page: "pages", document: "documents", record: "records", ordinance_item: "ordinance_items" };

function permissionEditor(rules) {
  const catalog = data.permission_catalog;
  const rows = stack();
  const view = element("fieldset", { class: "stack" }, element("legend", {}, t("Permissions")), rows);
  function addRule(rule = {}) {
    const permission = choose(catalog.map((item) => [item.id, t(item.label)]), rule.permission || catalog[0].id);
    const effect = choose([["allow", t("Allow")], ["deny", t("Deny")]], rule.deny ? "deny" : "allow");
    const scope = choose([["site", t("Entire site")], ["page", t("Page and its collections")],
      ["kind", t("Resource type")], ["resource", t("Specific resource")]], rule.scope?.type || "site");
    const kind = choose(resourceKinds.map(([value, label]) => [value, t(label)]), rule.scope?.kind || "page");
    const id = choose([], "", { required: true });
    const kindField = field("Resource type", kind);
    const idField = field("Page or resource", id);
    const note = text(t("Available once the permanent destruction workflow is implemented."));
    const update = (selected = id.value) => {
      const current = catalog.find(({ id }) => id === permission.value);
      scope.disabled = !current.scoped;
      note.hidden = !current.pending_workflow;
      if (!current.scoped) scope.value = "site";
      kindField.hidden = !["resource", "kind"].includes(scope.value);
      idField.hidden = !["resource", "page"].includes(scope.value);
      id.disabled = idField.hidden;
      const options = data[resourceLists[scope.value === "page" ? "page" : kind.value]];
      const values = options.map(({ id, value }) => [id, titleOf(value.title) || value.slug || id]);
      if (selected && !values.some(([id]) => id === selected)) values.unshift([selected, selected]);
      id.replaceChildren(...values.map(([id, label]) => new Option(label, id)));
      if (selected) id.value = selected;
    };
    const entry = element("fieldset", { class: "stack" }, element("legend", {}, t("Permission rule")),
      grid(field("Permission", permission), field("Effect", effect), field("Scope", scope), kindField, idField),
      note, row(button("Remove rule", () => { entries.delete(entry); entry.remove(); add.focus(); })));
    permission.addEventListener("change", () => update());
    scope.addEventListener("change", () => update(""));
    kind.addEventListener("change", () => update(""));
    update(rule.scope?.id);
    entries.set(entry, () => ({
      permission: permission.value, deny: effect.value === "deny",
      scope: { type: scope.value,
        ...(["kind", "resource"].includes(scope.value) ? { kind: kind.value } : {}),
        ...(["resource", "page"].includes(scope.value) ? { id: id.value } : {}),
      },
    }));
    rows.append(entry);
    return permission;
  }
  const entries = new Map();
  const add = button("Add permission rule", () => addRule().focus());
  for (const rule of rules) addRule(rule);
  view.append(row(add));
  return { view, value: () => [...entries.values()].map((read) => read()) };
}

function staffRoles(box) {
  if (!data.user.admin) {
    box.append(heading("Staff roles"), text(t("Only administrators can manage staff roles.")));
    return;
  }
  const labels = new Map(data.permission_catalog.map((item) => [item.id, item.label]));
  box.append(heading("Staff roles", null, button("Create role", () => roleDialog(), { class: "primary" })),
    panel(text(t("Assign a role in Staff accounts. New roles start without permissions.")),
      list(data.roles.map((role) => element("li", { class: "row space" },
        role.builtin ? element("details", {}, element("summary", {}, t(role.name) + " · " + t("Built-in")),
          list(role.rules.filter(({ permission }) => !data.permission_catalog.find(({ id }) => id === permission)?.pending_workflow)
            .map(({ permission }) => element("li", {}, t(labels.get(permission))))))
          : element("span", {}, role.name),
        role.builtin ? null : button("Edit", () => roleDialog(role), { "aria-label": t("Edit role") + " " + role.name }))))));
}

function roleDialog(existing = null) {
  return dialog(existing ? "Edit role" : "Create role", ({ close, finish }) => {
    const name = input({ required: true, value: existing?.name });
    const rules = permissionEditor(existing?.rules || []);
    const feedback = report();
    const save = element("button", { class: "primary", type: "submit" }, t(existing ? "Save" : "Create"));
    const path = existing ? "/api/roles/" + existing.id : "/api/roles";
    const complete = async (message) => {
      await refresh();
      finish(true);
      render();
      document.getElementById("main")?.focus();
      announce(t(message));
    };
    const submit = run(save, feedback, async () => {
      await api(path, { method: existing ? "PUT" : "POST", value: { name: name.value, rules: rules.value() } });
      await complete("Role saved.");
    });
    const remove = existing ? button("Delete role", () => {}) : null;
    if (remove) remove.addEventListener("click", run(remove, feedback, async () => {
      if (!await dialog("Delete role", ({ close, finish }) =>
        stack(text(existing.name), row(button("Delete role", () => finish(true)), close)))) return;
      await api(path, { method: "DELETE" });
      await complete("Role deleted.");
    }));
    return element("form", { class: "stack", onsubmit: (event) => { event.preventDefault(); submit(); } },
      field("Role name", name), rules.view, row(save, remove, close), feedback);
  });
}

window.addEventListener("hashchange", () => {
  if (data) { render(); document.querySelector("#main")?.focus(); }
});
window.addEventListener("online", () => {
  flushWorkingHistory().catch((error) => announce(t("Working metadata has not been saved") + " · " + error.message));
});
window.addEventListener("beforeunload", (event) => {
  if (retainedWork.length || editorial.pending()) {
    editorial.sendPending();
    event.preventDefault();
  }
});
try {
  await refresh();
  render();
} catch (error) {
  if (error.status === 401) login();
  else root.replaceChildren(element("main", { id: "main", class: "admin-main" }, heading("Administration"), element("p", { role: "alert" }, error.message)));
}
