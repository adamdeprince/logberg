function findPath(nodes, target, parents = []) {
  for (const node of nodes) {
    const path = [...parents, node];
    if (node.target === target) return path;
    if (node.children) {
      const found = findPath(node.children, target, path);
      if (found) return found;
    }
  }
}

export function destinationTree(nodes, { element, text, previous, locale, onSelect }) {
  const view = element("div", { class: "destination-tree" });
  const current = element("p", { class: "muted", role: "status", "data-selected-destination": "" });
  const normalize = value => value.normalize("NFD").replace(/\p{M}/gu, "").toLocaleLowerCase(locale);
  let selected = previous ? findPath(nodes, previous) : undefined;
  const expanded = new Set(selected?.slice(0, -1).map(node => node.id));
  let controls = new Map();

  function showSelected() {
    current.textContent = selected?.map(node => node.label).join(" › ") || "";
    current.hidden = !selected;
  }

  function setSelected(path) {
    controls.get(selected?.at(-1).target)?.setAttribute("aria-pressed", "false");
    selected = path;
    for (const parent of path?.slice(0, -1) || []) expanded.add(parent.id);
    controls.get(selected?.at(-1).target)?.setAttribute("aria-pressed", "true");
    showSelected();
  }

  function matching(nodes, words, trail = "") {
    const matches = [];
    for (const node of nodes) {
      const path = trail + " " + normalize(node.label + " " + (node.search || ""));
      if (words.every(word => path.includes(word))) {
        matches.push(node);
      } else if (node.children) {
        const children = matching(node.children, words, path);
        if (children.length) matches.push({ ...node, children, reveal: true });
      }
    }
    return matches;
  }

  function list(nodes, parents, filtering) {
    return element("ul", {}, nodes.map(node => {
      const path = [...parents, node];
      if (!node.children) {
        const control = element("button", { type: "button", "data-link-destination": node.target,
          "aria-pressed": String(selected?.at(-1).target === node.target),
          onclick: () => {
            setSelected(path);
            onSelect();
          } }, node.label);
        controls.set(node.target, control);
        return element("li", {}, control);
      }
      const branch = element("details", { open: node.reveal || expanded.has(node.id), "data-link-branch": node.id },
        element("summary", {}, node.label));
      const mount = () => {
        if (branch.open && branch.childElementCount === 1) branch.append(list(node.children, path, filtering));
      };
      mount();
      branch.addEventListener("toggle", () => {
        if (!view.contains(branch)) return;
        if (!filtering) {
          if (branch.open) expanded.add(node.id);
          else expanded.delete(node.id);
        }
        mount();
      });
      return element("li", {}, branch);
    }));
  }

  function filter(value) {
    const query = normalize(value).trim();
    const visible = query ? matching(nodes, query.split(/\s+/)) : nodes;
    controls = new Map();
    view.replaceChildren(visible.length ? list(visible, [], Boolean(query))
      : element("p", { class: "muted", role: "status" }, text("No matching destinations.")));
  }

  showSelected();
  filter("");
  return {
    view,
    current,
    filter,
    choice: () => selected?.at(-1),
    clear: () => setSelected(undefined),
  };
}
