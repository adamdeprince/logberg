import { Schema, DOMParser, DOMSerializer } from "prosemirror-model";
import { EditorState, NodeSelection } from "prosemirror-state";
import { EditorView } from "prosemirror-view";
import { schema as basic } from "prosemirror-schema-basic";
import { addListNodes, liftListItem, sinkListItem, splitListItem, wrapInList } from "prosemirror-schema-list";
import { baseKeymap, lift, setBlockType, toggleMark } from "prosemirror-commands";
import { closeHistory, history, redo, undo } from "prosemirror-history";
import { keymap } from "prosemirror-keymap";
import {
  addColumnAfter, addRowAfter, deleteColumn, deleteRow, deleteTable, goToNextCell,
  columnResizing, isInTable, selectionCell, TableMap, tableEditing, tableNodes, toggleHeaderRow,
} from "prosemirror-tables";
import { colorStyle, readColor } from "./design-language.js";
import { imageSizer, widthPercent } from "./image-sizing.js";

const defaultColumnWidth = 100;
const minColumnWidth = 25;

const table = tableNodes({
  tableGroup: "block",
  cellContent: "block+",
  cellAttributes: {
    scope: {
      default: null,
      getFromDOM: (dom) => dom.getAttribute("scope"),
      setDOMAttr: (value, attrs) => { if (value) attrs.scope = value; },
    },
  },
});
table.table.toDOM = (node) => {
  const widths = [];
  node.firstChild?.forEach((cell) => {
    for (let column = 0; column < cell.attrs.colspan; column++) widths.push(cell.attrs.colwidth?.[column] || 0);
  });
  if (!widths.some(Boolean)) return ["table", ["tbody", 0]];
  const total = widths.reduce((sum, width) => sum + (width || defaultColumnWidth), 0);
  const columns = widths.map((width) =>
    ["col", { style: "width:" + ((width || defaultColumnWidth) * 100 / total).toFixed(8) + "%" }]);
  return ["table", { "data-resized": "true" }, ["colgroup", ...columns], ["tbody", 0]];
};
const image = {
  ...basic.spec.nodes.get("image"),
  attrs: { ...basic.spec.nodes.get("image").attrs, displayWidth: { default: null } },
  parseDOM: [{
    tag: "img[src]",
    getAttrs: (dom) => /^\/media\/(?:[a-f0-9]{64}|[a-f0-9]{128})$/.test(dom.getAttribute("src") || "")
      ? { src: dom.getAttribute("src"), alt: dom.getAttribute("alt") || "", title: dom.getAttribute("title"),
          displayWidth: widthPercent(/^width:\s*(\d+)%;?$/.exec((dom.getAttribute("style") || "").trim())?.[1]) }
      : false,
  }],
  toDOM({ attrs: { src, alt, title, displayWidth } }) {
    return ["img", { src, alt, title, ...(displayWidth ? { style: "width:" + displayWidth + "%" } : {}) }];
  },
};
const ink = {
  attrs: { foreground: {}, background: { default: null } },
  parseDOM: [{ tag: "span[style]", getAttrs: (dom) => readColor(dom.getAttribute("style")) || false }],
  toDOM: (mark) => ["span", { style: colorStyle(mark.attrs) }, 0],
};
const link = {
  ...basic.spec.marks.get("link"),
  attrs: { href: { default: "#" }, title: { default: null }, target: { default: null }, label: { default: null } },
  parseDOM: [{
    tag: "a[href], a[data-target]",
    getAttrs: (element) => {
      const href = element.getAttribute("href") || "#";
      return /^(?:https?:\/\/|mailto:|tel:|\/(?!\/)|#)/i.test(href)
        ? { href, title: element.getAttribute("title"), target: element.getAttribute("data-target"),
            label: element.getAttribute("aria-label") }
        : false;
    },
  }],
  toDOM(mark) {
    const { href, target, title, label } = mark.attrs;
    return ["a", { href, title, "data-target": target, "aria-label": label }, 0];
  },
};
const contentSchema = new Schema({
  nodes: addListNodes(basic.spec.nodes.update("image", image), "paragraph block*", "block").append(table),
  marks: basic.spec.marks
    .update("link", link)
    .addToEnd("underline", { parseDOM: [{ tag: "u" }], toDOM: () => ["u", 0] })
    .addToEnd("ink", ink),
});

const legalSchema = new Schema({
  nodes: contentSchema.spec.nodes.remove("image").remove("heading")
    .remove("horizontal_rule").remove("code_block"),
  marks: contentSchema.spec.marks.remove("code").remove("ink"),
});

function parse(html, schema) {
  const template = document.createElement("template");
  template.innerHTML = html;
  return DOMParser.fromSchema(schema).parse(template.content);
}

function formatList(type) {
  return (state, dispatch, view) => {
    const { schema } = state;
    const { $from, $to } = state.selection;
    for (let depth = $from.depth; depth > 0; depth--) {
      const current = $from.node(depth);
      if (current.type !== schema.nodes.bullet_list && current.type !== schema.nodes.ordered_list) continue;
      if (current === $to.node(Math.min(depth, $to.depth)) && current.type !== type) {
        if (dispatch) dispatch(state.tr.setNodeMarkup($from.before(depth), type).scrollIntoView());
        return true;
      }
      if (current.type === type) return liftListItem(schema.nodes.list_item)(state, dispatch);
    }
    return wrapInList(type)(state, dispatch, view);
  };
}

function insertTable(state, dispatch) {
  const { schema } = state;
  const row = (cell, attrs) => schema.nodes.table_row.create(null,
    Array.from({ length: 2 }, () => cell.createAndFill(attrs)));
  const block = schema.nodes.table.create(null, [
    row(schema.nodes.table_header, { scope: "col" }),
    row(schema.nodes.table_cell, null),
  ]);
  dispatch(state.tr.replaceSelectionWith(block).scrollIntoView());
  return true;
}

function imageNodeView(node, view, getPos, text, editLink) {
  const preview = document.createElement("img");
  const sizer = imageSizer(preview, node.attrs.displayWidth, (displayWidth) => {
    const pos = getPos();
    if (pos === undefined || node.attrs.displayWidth === displayWidth) return;
    view.dispatch(closeHistory(view.state.tr.setNodeMarkup(pos, null, { ...node.attrs, displayWidth })));
  }, text);
  sizer.frame.contentEditable = "false";
  const linkButton = document.createElement("button");
  linkButton.type = "button";
  linkButton.className = "image-link-button";
  linkButton.textContent = "🔗";
  linkButton.addEventListener("click", () => {
    const pos = getPos();
    if (pos !== undefined) editLink(pos);
  });
  sizer.frame.prepend(linkButton);
  const paint = () => {
    preview.src = node.attrs.src;
    preview.alt = node.attrs.alt;
    preview.title = node.attrs.title || "";
    preview.draggable = false;
    const caption = text(view.state.schema.marks.link.isInSet(node.marks) ? "Edit image link" : "Link image");
    linkButton.setAttribute("aria-label", caption);
    linkButton.title = caption;
    sizer.update(node.attrs.displayWidth);
  };
  paint();
  return {
    dom: sizer.frame,
    update(next) {
      if (next.type !== node.type) return false;
      node = next;
      paint();
      return true;
    },
    selectNode: () => sizer.frame.classList.add("ProseMirror-selectednode"),
    deselectNode: () => sizer.frame.classList.remove("ProseMirror-selectednode"),
    ignoreMutation: () => true,
    stopEvent: (event) => Boolean(event.target.closest?.("button, input, label")),
  };
}

function setColumnWidth(view, tableNode, start, column, width) {
  const map = TableMap.get(tableNode);
  const transaction = view.state.tr;
  for (let row = 0; row < map.height; row++) {
    const index = row * map.width + column;
    const pos = map.map[index];
    if (row && pos === map.map[index - map.width]) continue;
    const cell = tableNode.nodeAt(pos);
    const widths = cell.attrs.colwidth?.slice() || Array(cell.attrs.colspan).fill(0);
    widths[column - map.colCount(pos)] = width;
    transaction.setNodeMarkup(start + pos, null, { ...cell.attrs, colwidth: widths });
  }
  if (transaction.docChanged) view.dispatch(transaction);
}

export function compose(container, {
  html, label, compact, change, chooseLink, chooseImage, chooseColor, chooseColumnWidth, text, legal = false, editorial, editorialDescription, editorialActive,
}) {
  const schema = legal ? legalSchema : contentSchema;
  const toolbar = document.createElement("div");
  toolbar.className = "format-bar";
  toolbar.setAttribute("role", "group");
  toolbar.setAttribute("aria-label", text("Formatting"));
  const primary = document.createElement("div");
  primary.className = "format-controls";
  const more = document.createElement("details");
  more.className = "format-more";
  more.dataset.phoneDisclosure = "";
  more.open = !compact;
  const summary = document.createElement("summary");
  summary.textContent = text("More formatting");
  const advanced = document.createElement("div");
  advanced.className = "format-controls";
  more.append(summary, advanced);
  toolbar.append(primary, more);
  const surface = document.createElement("div");
  surface.className = "compose-surface";
  const wrapper = document.createElement("div");
  wrapper.className = "composer";
  wrapper.append(toolbar, surface);
  container.append(wrapper);
  const marks = [];
  const view = new EditorView(surface, {
    state: EditorState.create({
      schema,
      doc: parse(html || "", schema),
      plugins: [
        history(),
        keymap({
          "Mod-z": undo,
          "Mod-Shift-z": redo,
          "Mod-y": redo,
          "Mod-b": toggleMark(schema.marks.strong),
          "Mod-i": toggleMark(schema.marks.em),
          "Mod-u": toggleMark(schema.marks.underline),
          Enter: splitListItem(schema.nodes.list_item),
          Tab: goToNextCell(1),
          "Shift-Tab": goToNextCell(-1),
        }),
        keymap(baseKeymap),
        columnResizing({ cellMinWidth: minColumnWidth, defaultCellMinWidth: defaultColumnWidth, lastColumnResizable: false }),
        tableEditing(),
      ],
    }),
    nodeViews: legal ? {} : { image: (node, view, getPos) => imageNodeView(node, view, getPos, text, editImageLink) },
    markViews: {
      // The editor uses buttons inside images. Published links are serialized separately.
      link() {
        const dom = document.createElement("span");
        dom.className = "editor-link";
        return { dom };
      },
    },
    attributes: {
      role: "textbox",
      "aria-multiline": "true",
      "aria-label": label,
      ...(editorialDescription && { "data-editorial-description": editorialDescription }),
      ...(editorialDescription && editorialActive && { "aria-describedby": editorialDescription }),
    },
    dispatchTransaction(transaction) {
      const { state: next, transactions } = this.state.applyTransaction(transaction);
      this.updateState(next);
      updateMarks(next);
      const changes = transactions.filter(entry => entry.docChanged);
      if (changes.length) {
        editorial?.(changes.flatMap(entry => entry.steps));
        const output = document.createElement("div");
        output.append(DOMSerializer.fromSchema(schema).serializeFragment(next.doc.content));
        change(output.innerHTML);
      }
    },
  });

  function updateMarks(state) {
    for (const [button, mark] of marks) {
      const { from, to, $from, empty } = state.selection;
      const active = empty
        ? Boolean(mark.isInSet(state.storedMarks || $from.marks()))
        : state.doc.rangeHasMark(from, to, mark);
      button.setAttribute("aria-pressed", String(active));
    }
  }

  function action(name, caption, command, { mark, group = primary } = {}) {
    const control = document.createElement("button");
    control.type = "button";
    control.className = "format-button";
    control.textContent = caption;
    control.setAttribute("aria-label", text(name));
    control.title = text(name);
    if (mark) marks.push([control, mark]);
    control.addEventListener("mousedown", (event) => event.preventDefault());
    control.addEventListener("pointerdown", (event) => {
      if (event.pointerType !== "mouse" && view.hasFocus()) event.preventDefault();
    });
    control.addEventListener("click", () => command());
    group.append(control);
    return control;
  }

  const run = (command) => {
    command(view.state, view.dispatch, view);
    view.focus();
  };
  async function editImageLink(pos) {
    const image = view.state.doc.nodeAt(pos);
    if (image?.type !== schema.nodes.image) return;
    const link = schema.marks.link;
    const current = link.isInSet(image.marks)?.attrs;
    const chosen = await chooseLink(current?.label, current?.target || current?.href, { image: true });
    if (!chosen || view.isDestroyed || !view.state.doc.nodeAt(pos)?.eq(image)) return;
    const end = pos + image.nodeSize;
    const transaction = closeHistory(view.state.tr).removeMark(pos, end, link);
    if (!chosen.unlink) {
      const { href, target, label } = chosen;
      transaction.addMark(pos, end, link.create({ href, target, label }));
    }
    view.dispatch(transaction.setSelection(NodeSelection.create(transaction.doc, pos)).scrollIntoView());
    view.focus();
  }
  action("Undo", "↶", () => run(undo), { group: advanced });
  action("Redo", "↷", () => run(redo), { group: advanced });
  if (!legal) {
    const paragraph = document.createElement("select");
    paragraph.setAttribute("aria-label", text("Text style"));
    for (const [value, title] of [["0", "Normal text"], ["2", "Heading 2"], ["3", "Heading 3"]]) {
      paragraph.append(new Option(text(title), value));
    }
    paragraph.addEventListener("change", () => run(paragraph.value === "0"
      ? setBlockType(schema.nodes.paragraph)
      : setBlockType(schema.nodes.heading, { level: Number(paragraph.value) })));
    advanced.append(paragraph);
    if (chooseColor) action("Text color", text("Text color"), async () => {
      const { from, to, empty, $from } = view.state.selection;
      const mark = schema.marks.ink;
      const active = mark.isInSet(view.state.storedMarks || $from.marks());
      const chosen = await chooseColor(active?.attrs);
      if (!chosen || view.isDestroyed) return;
      const color = chosen.foreground ? mark.create(chosen) : null;
      const transaction = view.state.tr;
      if (empty) {
        transaction.removeStoredMark(mark);
        if (color) transaction.addStoredMark(color);
      } else {
        transaction.removeMark(from, to, mark);
        if (color) transaction.addMark(from, to, color);
      }
      view.dispatch(transaction.scrollIntoView());
      view.focus();
    });
  }
  action("Bold", "B", () => run(toggleMark(schema.marks.strong)), { mark: schema.marks.strong }).classList.add("format-bold");
  action("Italic", "I", () => run(toggleMark(schema.marks.em)), { mark: schema.marks.em }).classList.add("format-italic");
  action("Underline", "U", () => run(toggleMark(schema.marks.underline)), { mark: schema.marks.underline }).classList.add("format-underline");
  action("Bulleted list", "• List", () => run(formatList(schema.nodes.bullet_list)));
  action("Numbered list", "1. List", () => run(formatList(schema.nodes.ordered_list)));
  action("Indent item", "→", () => run(sinkListItem(schema.nodes.list_item)), { group: advanced });
  action("Outdent item", "←", () => run(liftListItem(schema.nodes.list_item)), { group: advanced });
  action("Insert link", text("Link"), async () => {
    const { from, to } = view.state.selection;
    const first = view.state.doc.nodeAt(from);
    if (!legal && first?.type === schema.nodes.image && to === from + first.nodeSize) {
      await editImageLink(from);
      return;
    }
    const chosen = await chooseLink(view.state.doc.textBetween(from, to));
    if (!chosen || view.isDestroyed) return;
    const { href, target, label } = chosen;
    const transaction = view.state.tr;
    let hasImage = false;
    view.state.doc.nodesBetween(from, to, (node) => { hasImage ||= node.type === schema.nodes.image; });
    const mark = schema.marks.link.create({ href, target, label: hasImage ? label : null });
    if (from === to || (!hasImage && label !== view.state.doc.textBetween(from, to))) {
      transaction.replaceWith(from, to, schema.text(label || href, [mark]));
    } else {
      transaction.removeMark(from, to, schema.marks.link);
      transaction.addMark(from, to, mark);
    }
    view.dispatch(transaction.scrollIntoView());
    view.focus();
  });
  if (!legal && chooseImage) {
    action("Insert image", text("Image"), async () => {
      const chosen = await chooseImage();
      if (!chosen || view.isDestroyed) return;
      const node = schema.nodes.image.create({ src: "/media/" + chosen.asset, alt: chosen.alt, displayWidth: chosen.display_width });
      view.dispatch(view.state.tr.replaceSelectionWith(node).scrollIntoView());
      view.focus();
    });
  }
  action("Insert table", text("Table"), () => run(insertTable));
  const tableMenu = document.createElement("select");
  tableMenu.setAttribute("aria-label", text("Table actions"));
  tableMenu.append(new Option(text("Table actions"), ""));
  const tableActions = {
    "Add row": addRowAfter,
    "Add column": addColumnAfter,
    "Header row": toggleHeaderRow,
    "Delete row": deleteRow,
    "Delete column": deleteColumn,
    "Delete table": deleteTable,
  };
  for (const key of Object.keys(tableActions)) tableMenu.append(new Option(text(key), key));
  tableMenu.addEventListener("change", () => {
    const choice = tableMenu.value;
    tableMenu.value = "";
    if (choice) run(tableActions[choice]);
  });
  advanced.append(tableMenu);
  if (chooseColumnWidth) action("Set column width", text("Column width"), async () => {
    if (!isInTable(view.state)) {
      accessStatus(text("Place the cursor in a table cell first."));
      return;
    }
    const cell = selectionCell(view.state);
    const tableNode = cell.node(-1);
    const start = cell.start(-1);
    const column = TableMap.get(tableNode).colCount(cell.pos - start);
    const bounds = view.nodeDOM(cell.pos)?.getBoundingClientRect();
    const current = cell.nodeAfter.attrs.colwidth?.[0] || Math.round((bounds?.width || defaultColumnWidth) / cell.nodeAfter.attrs.colspan);
    const width = await chooseColumnWidth(current, minColumnWidth);
    if (width && !view.isDestroyed) {
      setColumnWidth(view, tableNode, start, column, width);
      view.focus();
    }
  }, { group: advanced });
  const accessibility = document.createElement("div");
  accessibility.className = "editor-check";
  accessibility.setAttribute("role", "status");
  accessibility.hidden = true;
  wrapper.append(accessibility);
  function accessStatus(message) {
    accessibility.hidden = false;
    accessibility.textContent = message;
  }
  action("Check accessibility", text("Check accessibility"), () => {
    const fragment = DOMSerializer.fromSchema(schema).serializeFragment(view.state.doc.content);
    const checks = [];
    let previous = 1;
    for (const heading of fragment.querySelectorAll("h2, h3")) {
      const level = Number(heading.tagName.slice(1));
      if (level > previous + 1) checks.push(text("Use heading levels in sequence."));
      previous = level;
    }
    if ([...fragment.querySelectorAll("table")].some((table) => !table.querySelector("th"))) {
      checks.push(text("Add headers to each data table using Table actions."));
    }
    if ([...fragment.querySelectorAll("a")].some((link) => !link.getAttribute("aria-label")?.trim() &&
        !link.textContent.trim() && !link.querySelector("img[alt]:not([alt=''])"))) {
      checks.push(text("Give each link an accessible name."));
    }
    if (fragment.querySelector("img:not([alt])")) {
      checks.push(text("Describe informative images or mark them decorative when inserting them."));
    }
    accessibility.hidden = false;
    if (checks.length) {
      const items = document.createElement("ul");
      for (const check of new Set(checks)) {
        const item = document.createElement("li");
        item.textContent = check;
        items.append(item);
      }
      accessibility.replaceChildren(items);
    } else {
      accessibility.textContent = text("The editor found no issues in its heading, table, link, and image checks.");
    }
  }, { group: advanced });
  updateMarks(view.state);
  return view;
}
