// Native disclosures and fragment navigation still work without this enhancement.
const dialog = document.querySelector(".highlight-dialog");
if (dialog?.showModal) {
  const title = dialog.querySelector("h2");
  const copy = dialog.querySelector(".dialog-copy");
  // Native focus restoration can precede the queued close event. Finish any
  // previous activation before reusing the same dialog for another link.
  let restore;
  function release(returnFocus) {
    const last = restore;
    restore = undefined;
    last?.(returnFocus);
  }
  dialog.addEventListener("close", () => {
    if (!dialog.open) release(true);
  });
  for (const summary of document.querySelectorAll("details[data-modal] > summary")) {
    summary.setAttribute("aria-haspopup", "dialog");
    summary.addEventListener("click", event => {
      event.preventDefault();
      release(false);
      title.textContent = summary.textContent;
      const contents = [...summary.parentElement.childNodes].filter(n => n !== summary);
      // Move live content so IDs, links and nested controls remain unique.
      const marker = document.createComment("dialog contents");
      summary.after(marker);
      copy.replaceChildren(...contents);
      restore = returnFocus => {
        marker.replaceWith(...copy.childNodes);
        if (returnFocus) summary.focus();
      };
      dialog.showModal();
      dialog.scrollTop = 0;
      title.focus();
    });
  }
  // Internal article links keep a permanent address and work without scripting.
  // Fetch the published page only on activation. Modified clicks still open it.
  for (const link of document.querySelectorAll("a[data-modal]")) {
    if (link.origin !== location.origin) continue;
    link.setAttribute("aria-haspopup", "dialog");
    link.addEventListener("click", async event => {
      if (event.button || event.ctrlKey || event.metaKey || event.shiftKey || event.altKey) return;
      event.preventDefault();
      release(false);
      const controller = new AbortController();
      const page = document.createElement("a");
      page.textContent = link.dataset.modal;
      page.href = link.href;
      title.textContent = link.textContent;
      copy.replaceChildren(page);
      copy.setAttribute("aria-busy", "true");
      restore = returnFocus => {
        controller.abort();
        copy.removeAttribute("aria-busy");
        copy.replaceChildren();
        if (returnFocus) link.focus();
      };
      dialog.showModal();
      dialog.scrollTop = 0;
      title.focus();
      try {
        const response = await fetch(page.href, { signal: controller.signal, mode: "same-origin", redirect: "error" });
        if (!response.ok) throw new Error();
        const article = new DOMParser().parseFromString(await response.text(), "text/html")
          .querySelector("main > article");
        if (!article?.querySelector("h1")) throw new Error();
        if (controller.signal.aborted || !dialog.open) return;
        article.querySelector("h1").remove();
        article.removeAttribute("aria-labelledby");
        for (const heading of article.querySelectorAll("h2")) {
          const sub = document.createElement("h3");
          sub.textContent = heading.textContent;
          heading.replaceWith(sub);
        }
        copy.append(article);
        copy.removeAttribute("aria-busy");
      } catch {
        if (!controller.signal.aborted && dialog.open) location.assign(page.href);
      }
    });
  }
  // A browser can clip a modal in the top layer to the first printed sheet.
  // Give the article a normal flow for pagination without closing the dialog.
  const print = document.createElement("div");
  print.className = "dialog-print";
  print.hidden = true;
  addEventListener("beforeprint", () => {
    const article = copy.querySelector("article");
    if (!dialog.open || !article) return;
    const heading = document.createElement("h1");
    heading.textContent = title.textContent;
    print.replaceChildren(heading, article.cloneNode(true));
    document.body.append(print);
  });
  addEventListener("afterprint", () => {
    print.remove();
    print.replaceChildren();
  });
  dialog.hidden = false;
}
