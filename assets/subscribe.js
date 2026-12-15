const enable = document.getElementById("push-enable");
const disable = document.getElementById("push-disable");
const status = document.getElementById("push-status");

if (enable && disable && status) {
  const lang = document.documentElement.lang || "en";
  const ios = /iPad|iPhone|iPod/.test(navigator.userAgent)
    || (navigator.userAgent.includes("Macintosh") && navigator.maxTouchPoints > 1);
  const standalone = navigator.standalone || window.matchMedia("(display-mode: standalone)").matches;

  if (ios && !standalone) {
    status.textContent = status.dataset.ios;
  } else if (!window.isSecureContext || !("serviceWorker" in navigator) || !("PushManager" in window)) {
    status.textContent = status.dataset.unavailable;
  } else {
    configure().catch(() => { status.textContent = status.dataset.failed; });
  }

  async function configure() {
    const response = await fetch("/subscribe/config.json", { cache: "no-store" });
    if (!response.ok) throw new Error("Notification preferences are unavailable");
    const { public_key } = await response.json();
    const key = Uint8Array.from(atob(public_key.replace(/-/g, "+").replace(/_/g, "/")), (ch) => ch.charCodeAt(0));
    await navigator.serviceWorker.register("/emergency-push-sw.js");
    const worker = await navigator.serviceWorker.ready;
    let subscription = await worker.pushManager.getSubscription();
    const currentKey = subscription?.options.applicationServerKey;
    if (currentKey && !sameKey(new Uint8Array(currentKey), key)) {
      await notifyServer("DELETE", { endpoint: subscription.endpoint });
      await subscription.unsubscribe();
      subscription = null;
    }
    if (subscription && Notification.permission === "granted") {
      await notifyServer("PUT", { ...subscription.toJSON(), language: lang });
    }
    paint();

    enable.addEventListener("click", async () => {
      enable.disabled = true;
      try {
        subscription ||= await worker.pushManager.subscribe({ userVisibleOnly: true, applicationServerKey: key });
        await notifyServer("PUT", { ...subscription.toJSON(), language: lang });
        paint();
        disable.focus();
      } catch {
        status.textContent = Notification.permission === "denied" ? status.dataset.blocked : status.dataset.failed;
      } finally {
        enable.disabled = false;
      }
    });

    disable.addEventListener("click", async () => {
      disable.disabled = true;
      try {
        if (subscription) {
          await notifyServer("DELETE", { endpoint: subscription.endpoint });
          await subscription.unsubscribe();
        }
        subscription = null;
        paint();
        enable.focus();
      } catch {
        status.textContent = status.dataset.failed;
      } finally {
        disable.disabled = false;
      }
    });

    function paint() {
      const enabled = !!subscription && Notification.permission === "granted";
      enable.hidden = enabled;
      disable.hidden = !enabled;
      status.textContent = Notification.permission === "denied" ? status.dataset.blocked
        : enabled ? status.dataset.on : status.dataset.off;
    }
  }

  function sameKey(left, right) {
    return left.length === right.length && left.every((byte, index) => byte === right[index]);
  }

  async function notifyServer(method, value) {
    const response = await fetch("/subscribe/push", {
      method, headers: { "Content-Type": "application/json", "X-Muni-Request": "web-push" },
      body: JSON.stringify(value),
    });
    if (!response.ok) throw new Error("Notification preference could not be saved");
  }
}
