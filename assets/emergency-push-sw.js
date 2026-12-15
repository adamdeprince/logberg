const tag = "municipal-emergency";
const messages = {
  en: ["Municipal emergency update", "Open the municipal website for the latest emergency information.", "All clear", "The municipality has ended its emergency alert.", "Emergency alert expired"],
  es: ["Actualización municipal de emergencia", "Abre el sitio municipal para consultar la información más reciente.", "Fin de la alerta", "El municipio ha dado por terminada su alerta de emergencia.", "Alerta de emergencia vencida"],
  fr: ["Mise à jour municipale d’urgence", "Consultez le site municipal pour connaître les dernières informations.", "Fin de l’alerte", "La municipalité a levé son alerte d’urgence.", "Alerte d’urgence expirée"],
};

self.addEventListener("install", () => self.skipWaiting());
self.addEventListener("activate", (event) => event.waitUntil(self.clients.claim()));

self.addEventListener("push", (event) => event.waitUntil(showAlert(event.data)));

async function showAlert(data) {
  let lang = "en";
  try { lang = data?.json()?.language || "en"; } catch { /* A generic title is still available. */ }
  const [generic, checkSite, allClear, ended, expired] = messages[lang.split("-")[0]] || messages.en;
  let title = generic;
  let body = checkSite;
  let path = "/trust";
  const abort = new AbortController();
  const timer = setTimeout(() => abort.abort(), 3500);
  try {
    const response = await fetch("/alerts/active.json", { cache: "no-store", signal: abort.signal });
    if (response.ok) {
      const state = await response.json();
      if (state.active) {
        const localized = (map) => map?.[lang] || map?.[state.default_language] || Object.values(map || {})[0];
        title = localized(state.title) || generic;
        body = localized(state.summary) || checkSite;
        path = "/emergency";
      } else if (state.expired) {
        title = expired;
      } else if (state.revision) {
        title = allClear;
        body = ended;
      }
    }
  } catch { /* Show a neutral notice when the current state cannot be fetched. */ }
  finally { clearTimeout(timer); }
  const url = new URL(path, self.location.origin);
  url.searchParams.set("lang", lang);
  await self.registration.showNotification(title, { body, tag, renotify: true, data: { url: url.href } });
}

self.addEventListener("notificationclick", (event) => {
  event.notification.close();
  event.waitUntil((async () => {
    const url = new URL(event.notification.data?.url || "/trust", self.location.origin);
    if (url.origin !== self.location.origin) return;
    for (const client of await self.clients.matchAll({ type: "window" })) {
      if (client.url === url.href) return client.focus();
    }
    return self.clients.openWindow(url.href);
  })());
});
