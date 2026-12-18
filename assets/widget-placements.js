const placeableTypes = new Set(["layout", "content", "documents", "ordinances", "blog", "records", "calendar", "traffic", "contact", "service_guide", "form", "embed"]);

export const placementId = widget => widget.placement || widget.id;
export const isPlaceable = widget => placeableTypes.has(widget.type);

export function browserHref(target) {
  const prefix = ["page:", "widget:", "placement:", "document:", "ordinance_item:"].find(prefix => target.startsWith(prefix));
  return prefix ? "/go/" + prefix.slice(0, -1) + "/" + target.slice(prefix.length) : target;
}

export function widgetTarget(value) {
  const match = /^(?:(widget|placement):|\/go\/(widget|placement)\/|(\/widgets\/))([a-f0-9-]{36})(?:[?#].*)?$/.exec(value || "");
  return match && (match[1] || match[2] || "widget") + ":" + match[4];
}

export function linkedTargets(source, substitute) {
  const found = new Set();
  let changed = false;
  const rewrite = value => {
    const target = widgetTarget(value);
    if (!target) return null;
    const next = substitute(target);
    if (next === undefined) return null;
    found.add(target);
    if (next && next !== target) {
      changed = true;
      return next;
    }
    return null;
  };
  const html = values => {
    for (const [lang, value] of Object.entries(values || {})) {
      if (!value.includes("widget") && !value.includes("placement")) continue;
      const markup = document.createElement("template");
      markup.innerHTML = value;
      let edited = false;
      for (const a of markup.content.querySelectorAll("a[href], a[data-target]")) {
        const next = rewrite(a.getAttribute("data-target") ?? a.getAttribute("href"));
        if (!next) continue;
        a.setAttribute("data-target", next);
        a.setAttribute("href", browserHref(next));
        edited = true;
      }
      if (edited) values[lang] = markup.innerHTML;
    }
  };
  const links = entries => {
    const pending = [...entries];
    while (pending.length) {
      const entry = pending.pop();
      if (entry.html) html(entry.html);
      if (entry.target) {
        const next = rewrite(entry.target);
        if (next) entry.target = next;
      }
      if (entry.children) for (const child of entry.children) pending.push(child);
    }
  };
  if (source.kind === "page") {
    for (const widget of (source.value.rows || []).flat()) {
      html(widget.html);
      const pending = widget.block ? [widget.block] : [];
      while (pending.length) {
        const block = pending.pop();
        if (block.kind === "link") {
          const next = rewrite(block.target);
          if (next) block.target = next;
        }
        for (const child of block.children || []) pending.push(child);
      }
      if (widget.links) links(widget.links);
      if (widget.actions) links(widget.actions);
      for (const post of widget.posts || []) html(post.html);
    }
  } else if (source.kind === "record") {
    for (const name of source.linkFields) {
      const next = rewrite(source.value.fields?.[name]);
      if (next) source.value.fields[name] = next;
    }
  } else {
    html(source.value.html);
  }
  return { found, changed };
}
