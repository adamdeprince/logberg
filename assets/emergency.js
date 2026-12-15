const dialog = document.querySelector("dialog[data-emergency]");
const ribbon = document.querySelector("[data-emergency-link]");

if (dialog && ribbon && typeof dialog.showModal === "function") {
  const storageKey = "muni-emergency-dismissed";
  let opener = ribbon;
  let dismissed;
  try { dismissed = sessionStorage.getItem(storageKey); } catch { /* Storage may be disabled. */ }

  function open(from) {
    opener = from;
    dialog.showModal();
    dialog.querySelector("h2").focus();
  }

  ribbon.setAttribute("aria-haspopup", "dialog");
  ribbon.addEventListener("click", (event) => {
    if (event.defaultPrevented || event.ctrlKey || event.metaKey || event.shiftKey || event.altKey) return;
    event.preventDefault();
    open(ribbon);
  });
  dialog.addEventListener("close", () => {
    try { sessionStorage.setItem(storageKey, dialog.dataset.emergency); } catch { /* Storage may be disabled. */ }
    opener.focus();
  });
  if (dialog.hasAttribute("data-emergency-home") && dismissed !== dialog.dataset.emergency) {
    open(ribbon);
  }
}
