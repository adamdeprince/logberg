function copyWithSelection(url, button) {
  const field = document.createElement("textarea");
  field.className = "visually-hidden";
  field.readOnly = true;
  field.value = url;
  document.body.append(field);
  try {
    field.select();
    return document.execCommand("copy");
  } catch {
    return false;
  } finally {
    field.remove();
    button.focus({ preventScroll: true });
  }
}

for (const control of document.querySelectorAll("[data-calendar-subscription]")) {
  const link = control.querySelector("a");
  const button = control.querySelector("button");
  const status = control.querySelector('[role="status"]');
  button.addEventListener("click", async () => {
    status.textContent = "";
    const url = link.href;
    try {
      await navigator.clipboard.writeText(url);
    } catch {
      if (!copyWithSelection(url, button)) {
        status.textContent = status.dataset.copyFailed;
        return;
      }
    }
    status.textContent = status.dataset.copied;
  });
  button.hidden = false;
}
