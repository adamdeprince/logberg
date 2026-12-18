import assert from "node:assert/strict";
import { pathToFileURL } from "node:url";
import { JSDOM } from "jsdom";
const dom = new JSDOM('<!doctype html><html><body><a class="skip"></a><div id="app"></div><div id="announcements"></div></body></html>', {url:"http://localhost/#pages", pretendToBeVisual:true});
const window = dom.window;
const phoneLayout = Object.assign(new window.EventTarget(), { matches: false });
window.matchMedia = () => phoneLayout;
for (const key of ["window","document","navigator","Node","Element","HTMLElement","Range","MutationObserver",
  "Option","sessionStorage","location","HTMLDialogElement","Text","DOMParser","getComputedStyle"]) {
  Object.defineProperty(globalThis, key, {configurable:true, value:key === "getComputedStyle" ? window[key].bind(window) : (key === "window" ? window : window[key])});
}
globalThis.Range.prototype.getClientRects ||= () => [];
globalThis.Range.prototype.getBoundingClientRect ||= () => ({left:0,right:0,top:0,bottom:0,width:0,height:0});
globalThis.HTMLDialogElement.prototype.showModal ||= function(){this.open = true;};
globalThis.HTMLDialogElement.prototype.close ||= function(){this.open = false;this.dispatchEvent(new window.Event("close"));};
globalThis.WebSocket = class extends window.EventTarget {
  static latest;
  constructor(url) { super(); this.url = url; globalThis.WebSocket.latest = this; }
  close() { this.dispatchEvent(new window.Event("close")); }
};
const page = "0e4e19f8-2d66-4c2e-ad31-44018dc00a91";
const draft = "52ed69fc-6d74-4044-9b34-051704165022";
const widget = "925832bf-cc61-49b8-8dbe-539f1fada5ef";
const ordinanceWidget = "c570a75e-9157-4c27-a9e6-71d78ea0a501";
const ordinancePage = "0e4e19f8-2d66-4c2e-ad31-44018dc00a92";
const ordinanceSection = "f2be8051-f9b3-4882-9944-d6d3527a6244";
const secondPlacementPage = "b3a36d56-599b-484e-9338-34904e3ce9cf";
const linksPage = "067ae0b3-2b21-4c16-a9ec-2b234daca7f8";
const linksMenu = "5e521533-7e20-4cb1-be01-ab69c2390bc8";
const meetings = Array.from({ length: 20 }, (_, index) => ({
  id: crypto.randomUUID(), type: "calendar", title: { en: "Public Meeting " + String(index + 1).padStart(2, "0") }, fields: [],
}));
const meetingPages = ["North", "Central", "South", "West"].map(place => ({
  id: crypto.randomUUID(),
  value: {
    title: { en: place + " Hall" }, slug: place.toLowerCase() + "-hall",
    rows: meetings.map(meeting => [{ ...meeting, placement: crypto.randomUUID() }]),
  },
}));
let placementTest = false;
let saved;
let notifySaved;
const savedRequest = new Promise((resolve) => { notifySaved = resolve; });
let changes = [];
let connection;
let publicEmergency;
let policy = { enabled: false, epoch: "00000000-0000-0000-0000-000000000000", version: 0 };
const policyChanges = [];
const editorialBatches = [];
const roles = [{id:"owner",name:"Administrator",builtin:true,rules:[]}];
const accounts = [];
const agentCalls = [];
const uploadQueries = [];
const sharedCalendars = { [crypto.randomUUID()]: {en:"Road Crew"}, [crypto.randomUUID()]: {en:"Water Commission"} };
function state() { return {
 user:{id:"admin",name:"Admin",role:"owner",locale:"en",admin:true,can_edit:true,rules:[]}, settings:{calendars:sharedCalendars,name:{en:"Town office"},default_language:"en",languages:["en","es"],home:page},
 origin:"http://public.localhost", virtual_hosts:[], public_signing:true, provenance:policy, pages:[
   {id:page,value:{slug:"home",title:{en:"Town home"},rows:[[{id:widget,type:"content",title:{en:"Introduction"},
     html:{en:'<p>Welcome</p><p><img src="/media/' + "a".repeat(128) + '" alt="Creek" style="width:65%"></p>'},
     images:[{asset:"a".repeat(128),accessibility:{mode:"manual",description:{en:"Creek"},transcription:{}}}]}]]}},
   {id:ordinancePage,value:{slug:"code",title:{en:"Municipal code"},presentation:{paths:{en:"/code.html"}},rows:[[{id:ordinanceWidget,type:"ordinances",title:{en:"Town ordinances"}}]]}},
   {id:secondPlacementPage,value:{slug:"community",title:{en:"Community"},rows:[]}},
   {id:linksPage,value:{slug:"resources",title:{en:"Resources"},rows:[[{id:linksMenu,type:"menu",title:{en:"Links"},links:[]}]]}},
   ...(placementTest ? meetingPages : []),
 ],
 ordinance_items:[{id:ordinanceSection,value:{widget:ordinanceWidget,parent:null,position:1,title:{en:"Parks"},html:{}}}],
 documents:[],records:[],requests:[],accounts,submissions:[],providers:connection ? ["codex"] : [],drafts:[{id:draft,value:{author:"admin",status:"open",title:"Draft"}}],
 roles,permission_catalog:[{id:"edit_content",label:"Edit content",scoped:true}]
}; }
globalThis.fetch = async (url, options={}) => {
  if (url === "/api/uploads/space") return Response.json({ available_bytes: 123456 });
  if (url.startsWith("/api/uploads?") && options.method === "POST") {
    uploadQueries.push(new URL(url, location.href).searchParams);
    return Response.json({asset: "b".repeat(128), mime: "image/jpeg"});
  }
  if (url === "/api/state") return Response.json(state());
  if (url === "/api/design/google-fonts") return Response.json({families: ["Lora", "Roboto"]});
  if (url === "/api/emergency" && options.method === "PUT") {
    publicEmergency = JSON.parse(options.body);
    return new Response(null, { status: 204 });
  }
  if (url === "/api/emergency") return Response.json({ message: publicEmergency?.message, presets: [] });
  if (url === "/api/provenance" && options.method === "PUT") {
    const change = JSON.parse(options.body);
    assert.equal(change.expected, policy.epoch);
    policyChanges.push(change.enabled);
    policy = { enabled: change.enabled, epoch: crypto.randomUUID(), version: policy.version + 1 };
    return Response.json(policy);
  }
  if (url.startsWith("/api/provenance/batches/") && options.method === "POST") {
    editorialBatches.push(JSON.parse(options.body));
    return new Response(null, { status:204 });
  }
  if (url === "/api/roles" && options.method === "POST") {
    roles.push({id:"department-editor", ...JSON.parse(options.body)});
    return Response.json({id:"department-editor"}, {status:201});
  }
  if (url === "/api/accounts" && options.method === "POST") {
    const { username, name, role, permission_overrides } = JSON.parse(options.body);
    accounts.push({ id:username, name, role, permission_overrides });
    return new Response(null, {status:201});
  }
  if (url === "/api/drafts/" + draft && options.method === "PUT") {
    saved = JSON.parse(options.body);
    if (placementTest) {
      const merged = new Map(changes.map(edit => [edit.kind + ":" + edit.target, edit]));
      for (const edit of saved.edits) merged.set(edit.kind + ":" + edit.target, edit);
      changes = [...merged.values()];
    } else changes = saved.edits;
    notifySaved();
    return new Response(null,{status:204});
  }
  if (url === "/api/drafts/" + draft) return Response.json({draft:{id:draft,revision:5,value:{author:"admin",status:"open"}},edits:changes});
  if (url === "/api/ai/connections" && options.method === "PUT") {
    connection = JSON.parse(options.body);
    return new Response(null, { status: 204 });
  }
  if (url === "/api/ai/connections") return Response.json([
    { provider: "codex", model: connection?.model ?? null, source: connection ? "saved" : "unconfigured" },
  ]);
  if (url === "/api/ai/agent") {
    const input = JSON.parse(options.body);
    agentCalls.push(input);
    if (agentCalls.length === 1) {
      return Response.json({ status: "inspected", summary: "Inspected pages", revision: 5, receipt: { tool: "inspect" } });
    }
    if (agentCalls.length === 2) {
      return Response.json({ status: "staged", summary: "Staged a banner", revision: 6, receipt: { tool: "stage" } });
    }
    return Response.json({ status: "finished", summary: "Banner is ready for review", revision: 6 });
  }
  throw new Error("Unexpected route " + url);
};
await import(pathToFileURL(process.cwd()+"/target/ui/admin.js").href);
assert.match(document.querySelector("h1").textContent,/Pages/);
assert.deepEqual([...document.querySelectorAll(".page-index > li > :nth-child(2)")].map(node => node.textContent),
  ["/", "/code.html", "/pages/community", "/pages/resources"]);
assert(!document.querySelector('button[aria-label="Withdraw Town home"]'));
assert(document.querySelector('button[aria-label="Withdraw Municipal code"]'));
async function navigate(hash) {
  const navigation = new Promise((resolve) => window.addEventListener("hashchange", resolve, { once: true }));
  window.location.hash = hash;
  await navigation;
}
await navigate("#pages/" + page);
const edit = document.querySelector(".ProseMirror");
assert(edit && edit.getAttribute("role") === "textbox");
const find = label => [...document.querySelectorAll("button")].find(node => node.getAttribute("aria-label") === label);
find("Bulleted list").click();
assert(edit.querySelector("ul li"), edit.innerHTML);
find("Numbered list").click();
assert(edit.querySelector("ol li"), edit.innerHTML);
find("Insert table").click();
assert.equal(edit.querySelectorAll("table th").length, 2);
assert.equal(edit.querySelectorAll("table td").length, 2);
find("Check accessibility").click();
assert.match(document.querySelector(".editor-check").textContent,/editor found no issues/);
const withText = (label) => [...document.querySelectorAll("button")].find((button) => button.textContent === label);
find("Insert image").click();
const picker = document.querySelector('dialog input[type="file"]');
const optimize = document.querySelector('dialog input[type="checkbox"]');
assert(optimize.closest("label").hidden);
async function pickImage(bytes) {
  const file = new File([Uint8Array.from(bytes)], "town.jpg", {type:"image/jpeg"});
  Object.defineProperty(picker, "files", {value:[file], configurable:true});
  picker.dispatchEvent(new window.Event("change", {bubbles:true}));
  await new Promise(resolve => setImmediate(resolve));
}
await pickImage([255,216,255]);
assert(!optimize.closest("label").hidden && !optimize.checked);
withText("Upload").click();
await new Promise(resolve => setImmediate(resolve));
assert.equal(uploadQueries[0].get("optimize_jpeg"), null);
optimize.click();
withText("Upload").click();
await new Promise(resolve => setImmediate(resolve));
assert.equal(uploadQueries[1].get("optimize_jpeg"), "true");
await pickImage([137,80,78,71]);
assert(optimize.closest("label").hidden && !optimize.checked);
picker.closest("dialog").close();
await new Promise(resolve => setImmediate(resolve));
async function expandBranch(view, id) {
  const branch = view.querySelector(`[data-link-branch="${id}"]`);
  assert(branch, "Missing destination branch " + id);
  if (!branch.open) {
    const opened = new Promise(resolve => branch.addEventListener("toggle", resolve, { once: true }));
    branch.querySelector("summary").click();
    await opened;
  }
  return branch;
}
const corner = find("Resize image");
assert(corner);
corner.dispatchEvent(new window.KeyboardEvent("keydown", { key: "ArrowLeft", bubbles: true }));
assert.equal(edit.querySelector(".image-sizer").style.width, "60%");
const frame = edit.querySelector(".image-sizer");
Object.defineProperty(frame.parentElement, "clientWidth", { value: 400 });
for (const [type, x] of [["pointerdown", 20], ["pointermove", 100], ["pointerup", 100]]) {
  const event = new window.MouseEvent(type, { clientX: x, button: 0, bubbles: true });
  Object.defineProperty(event, "pointerId", { value: 1 });
  corner.dispatchEvent(event);
}
assert.equal(frame.style.width, "80%");
find("Undo").click();
assert.equal(edit.querySelector(".image-sizer").style.width, "60%");
find("Redo").click();
assert.equal(edit.querySelector(".image-sizer").style.width, "80%");

find("Link image").focus();
find("Link image").click();
const imageLink = document.querySelector("dialog");
imageLink.querySelector("input").value = "Read the town code";
const pagesBranch = await expandBranch(imageLink, "Pages");
pagesBranch.querySelector(`[data-link-destination="page:${ordinancePage}"]`).click();
imageLink.querySelector('button[type="submit"]').click();
await new Promise((resolve) => setImmediate(resolve));
assert(find("Edit image link"));
assert(!edit.querySelector("a button"), "Editor controls cannot sit inside a link");
find("Edit image link").click();
assert.equal(document.querySelector('dialog [aria-pressed="true"][data-link-destination]').dataset.linkDestination, "page:" + ordinancePage);
withText("Remove image link").click();
await new Promise((resolve) => setImmediate(resolve));
assert(find("Link image"));
find("Undo").click();
assert(find("Edit image link"));
assert.equal(edit.querySelector(".image-sizer").style.width, "80%");

const welcome = [...edit.querySelectorAll("p")].find((paragraph) => paragraph.textContent === "Welcome");
assert(welcome);
edit.focus();
const selection = window.getSelection();
const range = document.createRange();
range.selectNodeContents(welcome);
selection.removeAllRanges();
selection.addRange(range);
document.dispatchEvent(new window.Event("selectionchange"));
find("Text color").click();
const colorDialog = document.querySelector("dialog");
const colors = colorDialog.querySelector("select");
const [ink, paper] = colorDialog.querySelectorAll('input[type="color"]');
const inheritBackground = colorDialog.querySelector('input[type="checkbox"]');
colors.value = "0";
colors.dispatchEvent(new window.Event("change"));
assert.equal(ink.value, "#172d24");
assert.equal(paper.value, "#eaf4ed");
assert.equal(inheritBackground.checked, false);
assert(!withText("Apply").disabled);
paper.value = "#000000";
paper.dispatchEvent(new window.Event("input"));
assert.equal(colors.value, "custom");
assert.equal(ink.value, "#172d24");
assert(withText("Apply").disabled);
ink.value = "#ffffff";
ink.dispatchEvent(new window.Event("input"));
assert.equal(paper.value, "#000000");
assert(!withText("Apply").disabled);
inheritBackground.click();
assert.equal(paper.value, "#ffffff");
assert(withText("Apply").disabled);
paper.value = "#000000";
paper.dispatchEvent(new window.Event("input"));
assert.equal(inheritBackground.checked, false);
withText("Apply").click();
await new Promise((resolve) => setImmediate(resolve));
assert.equal(welcome.querySelector("span").style.color, "rgb(255, 255, 255)");
assert.equal(welcome.querySelector("span").style.backgroundColor, "rgb(0, 0, 0)");

const font = document.querySelector("#edit-" + widget + " select");
font.value = "browse-google";
font.dispatchEvent(new window.Event("change", { bubbles: true }));
const fontDialog = document.querySelector("dialog");
await new Promise((resolve) => setImmediate(resolve));
assert.deepEqual([...fontDialog.querySelectorAll("datalist option")].map((option) => option.value), ["Lora", "Roboto"]);
fontDialog.querySelector("input").value = "Lora";
fontDialog.querySelector('button[type="submit"]').click();
await new Promise((resolve) => setImmediate(resolve));
assert.equal(font.selectedOptions[0].textContent, "Lora");
assert(document.head.querySelector('link[href="https://fonts.googleapis.com/css2?family=Lora&display=swap"]'));

withText("Page background").click();
const background = document.querySelector('dialog input[type="color"]');
background.value = "#184130";
background.dispatchEvent(new window.Event("input"));
withText("Apply").click();
await new Promise((resolve) => setImmediate(resolve));
withText("Add beside").click();
const modal = document.querySelector("dialog");
modal.querySelector("select").value = "documents";
withText("Create").click();
await new Promise((resolve) => setImmediate(resolve));
assert.equal(document.querySelectorAll(".layout-row .widget-card").length, 2);
const beforeSave = document.querySelector(".ProseMirror");
withText("Save to change set").click();
await savedRequest;
assert(saved);
assert.equal(saved.edits[0].value.rows[0][1].type, "documents");
assert.match(saved.edits[0].value.rows[0][0].html.en, /<table>/);
assert.match(saved.edits[0].value.rows[0][0].html.en, /<ol>/);
assert.deepEqual(saved.edits[0].value.rows[0][0].font, { google: "Lora" });
assert.equal(saved.edits[0].value.background, "#184130");
assert.match(saved.edits[0].value.rows[0][0].html.en, /style="width:\s*80%;?"/);
const linked = document.createElement("template");
linked.innerHTML = saved.edits[0].value.rows[0][0].html.en;
const imageAnchor = linked.content.querySelector('a[aria-label="Read the town code"]');
assert.equal(imageAnchor.getAttribute("href"), "/go/page/" + ordinancePage);
assert.equal(imageAnchor.querySelector("img").alt, "Creek");
await new Promise((resolve) => setImmediate(resolve));
assert.equal(document.querySelector(".ProseMirror"), beforeSave, "Saving should preserve the current editor");

phoneLayout.matches = true;
phoneLayout.dispatchEvent(Object.assign(new window.Event("change"), { matches: true }));
const originalNav = document.querySelector(".admin-navigation");
assert.equal(originalNav.open, false);
await navigate("#pages");
const phoneNav = document.querySelector(".admin-navigation");
assert.equal(phoneNav.open, false);
phoneNav.querySelector("summary").click();
assert.equal(phoneNav.open, true);
assert.equal(phoneNav.querySelector('[aria-current="page"]').textContent, "Pages");
await navigate("#pages/" + page);
assert.equal(document.querySelector(".admin-navigation").open, false);
const phoneWidget = document.getElementById("edit-" + widget);
assert.equal(phoneWidget.open, false);
assert.equal(phoneWidget.querySelector(".ProseMirror"), null);
const opened = new Promise((resolve) => phoneWidget.addEventListener("toggle", resolve, { once: true }));
phoneWidget.querySelector("summary").click();
await opened;
const phoneEditor = phoneWidget.querySelector(".ProseMirror");
assert(phoneEditor?.querySelector("table"));
const formatting = phoneWidget.querySelector(".format-more");
assert.equal(formatting.open, false);
formatting.querySelector("summary").click();
assert.equal(formatting.open, true);
assert(formatting.querySelector('select[aria-label="Table actions"]'));
phoneLayout.matches = false;
phoneLayout.dispatchEvent(Object.assign(new window.Event("change"), { matches: false }));
assert.equal(document.querySelector(".admin-navigation").open, true);
assert.equal(phoneWidget.querySelector(".ProseMirror"), phoneEditor);

for (const kind of ["banner", "menu", "search", "blog"]) {
  withText("Add a widget").click();
  document.querySelector("dialog select").value = kind;
  document.querySelector("dialog button.primary").click();
  await new Promise((resolve) => setImmediate(resolve));
}
const bannerEditor = document.querySelector(".widget-settings");
assert.equal(bannerEditor.querySelector("summary").textContent, "Banner");
assert(bannerEditor.querySelector('input[type="checkbox"]'));
bannerEditor.querySelector('input[type="checkbox"]').click();
const bannerHeight = bannerEditor.querySelector('input[name="banner-height"]');
bannerHeight.value = "240";
bannerHeight.dispatchEvent(new window.Event("input", { bubbles: true }));
assert(!withText("Add banner link"));
const menuEditor = [...document.querySelectorAll(".widget-settings")]
  .find((node) => node.querySelector("summary").textContent === "Menu");
const menuLayout = [...menuEditor.querySelectorAll("select")].find((node) => node.querySelector('option[value="grid"]'));
menuLayout.value = "grid";
menuLayout.dispatchEvent(new window.Event("change", { bubbles: true }));
const [columns, rows] = menuEditor.querySelectorAll('input[type="number"]');
for (const field of [columns, rows]) {
  field.value = "3";
  field.dispatchEvent(new window.Event("input", { bubbles: true }));
}
const menuWidth = [...menuEditor.querySelectorAll("select")].find((node) => node.querySelector('option[value="full"]'));
menuWidth.value = "full";
menuWidth.dispatchEvent(new window.Event("change", { bubbles: true }));
menuEditor.querySelector('input[type="checkbox"]').click();
withText("Menu colors").click();
const menuColors = document.querySelector("dialog select");
menuColors.value = "1";
menuColors.dispatchEvent(new window.Event("change"));
withText("Apply").click();
await new Promise((resolve) => setImmediate(resolve));
withText("Menu button colors").click();
let buttonColors = document.querySelector("dialog select");
assert.equal(buttonColors.selectedOptions[0].textContent, "Use menu colors");
buttonColors.value = "2";
buttonColors.dispatchEvent(new window.Event("change"));
withText("Apply").click();
await new Promise((resolve) => setImmediate(resolve));
withText("Menu button colors").click();
buttonColors = document.querySelector("dialog select");
assert.equal(buttonColors.value, "2");
buttonColors.value = "inherit";
buttonColors.dispatchEvent(new window.Event("change"));
withText("Apply").click();
await new Promise((resolve) => setImmediate(resolve));
withText("Menu button colors").click();
buttonColors = document.querySelector("dialog select");
assert.equal(buttonColors.value, "inherit");
buttonColors.value = "2";
buttonColors.dispatchEvent(new window.Event("change"));
withText("Apply").click();
await new Promise((resolve) => setImmediate(resolve));
withText("Add flexible spacer").click();
withText("Add HTML menu item").click();
const menuHtml = document.querySelector("dialog .ProseMirror");
assert(menuHtml);
assert.equal(menuHtml.closest("dialog").querySelector('[style*="--content-foreground"]').style.getPropertyValue("--content-foreground"), "#142c51");
menuHtml.focus();
const paste = new window.Event("paste", { bubbles: true, cancelable: true });
Object.defineProperty(paste, "clipboardData", { value: {
  getData: (type) => type === "text/html" ? "<p>Hours and directions</p>" : "Hours and directions",
  types: ["text/html", "text/plain"],
} });
menuHtml.dispatchEvent(paste);
withText("Done").click();
await new Promise((resolve) => setImmediate(resolve));
withText("Add blog post").click();
const blogForm = document.querySelector("dialog form");
const postTitle = blogForm.querySelector('input:not([type="date"])');
postTitle.value = "Winter walking routes";
postTitle.dispatchEvent(new window.Event("input", { bubbles: true }));
blogForm.querySelector('input[type="date"]').value = "2026-12-04";
assert(blogForm.querySelector('.ProseMirror[aria-label="Post content (en)"]'));
blogForm.querySelector('button[type="submit"]').click();
await new Promise((resolve) => setImmediate(resolve));
assert(!document.querySelector("dialog"));
withText("Save to change set").click();
await new Promise((resolve) => setImmediate(resolve));
assert.equal(saved.edits[0].value.rows[0][0].search, true);
assert.equal(saved.edits[0].value.rows[0][0].height_px, 240);
const menu = saved.edits[0].value.rows.flat().find(widget => widget.type === "menu");
assert.deepEqual(menu.grid, { columns: 3, rows: 3 });
assert.equal(menu.width, "full");
assert.equal(menu.separators, true);
assert.deepEqual(menu.colors, { foreground: "#142c51", background: "#e8f1ff" });
assert.deepEqual(menu.button_colors, { foreground: "#453315", background: "#fff4dc" });
assert.deepEqual(menu.links[0], { spacer: "stretch" });
assert.match(menu.links[1].html.en, /Hours and directions/);
assert(saved.edits[0].value.rows.flat().some(widget => widget.type === "search"));
const blog = saved.edits[0].value.rows.flat().find(widget => widget.type === "blog");
assert.equal(blog.posts.length, 1);
assert.equal(blog.posts[0].title.en, "Winter walking routes");
assert.equal(blog.posts[0].date, "2026-12-04");

await navigate("#ai-connections");
await new Promise((resolve) => setImmediate(resolve));
const connectionForm = document.querySelector("main form");
connectionForm.querySelector('input[type="password"]').value = "fixture-api-key";
connectionForm.querySelector('input:not([type="password"])').value = "fixture-model";
withText("Save connection").click();
await new Promise((resolve) => setImmediate(resolve));
assert.equal(connection.model, "fixture-model");
assert.match(document.querySelector("main").textContent, /Saved connection/);
assert.equal(document.querySelector('main input[type="password"]').value, "");

await navigate("#assist");
document.querySelector("main textarea").value = "Add a banner to the homepage";
withText("Run agent").click();
await new Promise((resolve) => setImmediate(resolve));
assert.deepEqual(agentCalls.map((call) => call.expected), [5, 5, 6]);
assert.equal(agentCalls[2].history.at(-1).tool, "stage");
assert.match(document.querySelector("main").textContent, /Banner is ready for review/);
assert(document.querySelector('a[href="#changes/' + draft + '"]'));

await navigate("#ordinances/" + ordinanceWidget + "/" + ordinanceSection);
assert.equal(document.querySelector("#ordinance-section-heading").textContent, "Section 1. Parks");
phoneLayout.matches = true;
withText("Add subsection or line item").click();
const legalEditor = document.querySelector('dialog .ProseMirror[aria-label="Legal text"]');
assert(legalEditor);
assert.equal(find("Insert image"), undefined);
assert.equal(document.querySelector('dialog select[aria-label="Text style"]'), null);
assert.equal(document.querySelector("dialog .format-more").open, false);
const ordinanceTitle = [...document.querySelectorAll("dialog label")].find((label) =>
  label.textContent === "Heading (optional)").querySelector("input");
ordinanceTitle.value = "Hours";
ordinanceTitle.dispatchEvent(new window.Event("input"));
withText("Save to change set").click();
await new Promise((resolve) => setImmediate(resolve));
assert.equal(saved.edits[0].kind, "ordinance_item");
assert.equal(saved.edits[0].value.parent, ordinanceSection);
assert.equal(saved.edits[0].value.title.en, "Hours");

await navigate("#roles");
withText("Create role").click();
const roleModal = document.querySelector("dialog");
const labeled = (modal, label) => [...modal.querySelectorAll("label")].find((node) =>
  node.firstChild?.textContent === label)?.querySelector("input,select");
labeled(roleModal, "Role name").value = "Parks editor";
withText("Add permission rule").click();
const scope = labeled(roleModal, "Scope");
scope.value = "page";
scope.dispatchEvent(new window.Event("change"));
labeled(roleModal, "Page or resource").value = ordinancePage;
withText("Create").click();
await new Promise((resolve) => setImmediate(resolve));
assert.deepEqual(roles.at(-1).rules, [{ permission:"edit_content",deny:false,scope:{type:"page",id:ordinancePage} }]);
assert.match(document.querySelector("main").textContent, /Parks editor/);

await navigate("#settings");
async function selectFavicon(container) {
  const clickIn = (node,label) => [...node.querySelectorAll("button")].find(b=>b.textContent===label).click();
  clickIn(container,"Upload favicon");
  const dialog = [...document.querySelectorAll("dialog")].at(-1);
  const picker = dialog.querySelector('input[type="file"]');
  assert(picker.accept.includes(".ico"));
  Object.defineProperty(picker,"files",{value:[new File([Uint8Array.of(255,216,255)], "town.jpg", { type:"image/jpeg" })]});
  clickIn(dialog,"Upload");
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(uploadQueries.at(-1).get("draft"),draft);
  clickIn(dialog,"Save");
  await new Promise(resolve => setImmediate(resolve));
  assert(container.querySelector('img[alt="Current favicon"]').src.endsWith("/media/"+"b".repeat(128)));
}
await selectFavicon(document.querySelector("main"));
withText("Remove favicon").click();
assert(!document.querySelector('img[alt="Current favicon"]'));
withText("Create virtual host").click();
const hostModal = document.querySelector("dialog");
assert.match(hostModal.textContent, /does not create DNS records/);
labeled(hostModal, "Hostname").value = "library.example.gov";
labeled(hostModal, "Home page").value = secondPlacementPage;
await selectFavicon(hostModal);
hostModal.querySelector("button.primary").click();
await new Promise((resolve) => setImmediate(resolve));
const hostEdit = saved.edits[0];
assert.equal(hostEdit.kind, "virtual_host");
assert.deepEqual(hostEdit.value, { hostname: "library.example.gov", home: secondPlacementPage, favicon:{asset:"b".repeat(128)} });
assert(document.querySelector('a[href="/changeset/' + draft + '/hosts/' + hostEdit.target + '/"]'));
withText("Create account").click();
const accountModal = document.querySelector("dialog");
labeled(accountModal, "Username").value = "clerk";
labeled(accountModal, "Name").value = "Municipal clerk";
labeled(accountModal, "Password").value = "fixture-password";
labeled(accountModal, "Role").value = "department-editor";
labeled(accountModal, "Role").dispatchEvent(new window.Event("change"));
const accountSubmit = accountModal.querySelector("form button.primary");
// The browser invokes the form submit when an employee submits it with Enter.
accountSubmit.click();
await new Promise((resolve) => setImmediate(resolve));
assert.equal(accounts[0]?.role, "department-editor");
assert.match(document.querySelector("main").textContent, /Municipal clerk/);

await navigate("#emergency");
await new Promise((resolve) => setImmediate(resolve));
withText("Write a custom alert").click();
const emergency = document.querySelector("dialog");
assert(emergency.querySelector('.ProseMirror[aria-label="Emergency message (en)"]'));
for (const [label, value] of [["Emergency title", "Snow emergency"],
  ["Short description for the ribbon", "Road closures"]]) {
  const field = labeled(emergency, label);
  field.value = value;
  field.dispatchEvent(new window.Event("input", { bubbles: true }));
}
withText("Publish alert now").click();
await new Promise((resolve) => setImmediate(resolve));
assert.deepEqual(publicEmergency.message.title, { en: "Snow emergency" });
assert.equal(publicEmergency.action, "publish");

await navigate("#settings");
const publication = [...document.querySelectorAll("fieldset")].find((fieldset) => fieldset.firstElementChild.textContent === "Publication languages");
assert(publication);
const french = [...publication.querySelectorAll("label")].find((label) => label.textContent.trim() === "French");
assert(french?.querySelector("input[type=checkbox]"));
french.querySelector("input").click();
assert([...labeled(document.querySelector("main"), "Default language").options].some((option) => option.value === "fr"));

globalThis.WebSocket.latest.dispatchEvent(new window.MessageEvent("message", { data: JSON.stringify({
  revision: "8:7", conflicts: [{ draft, kind: "page", target: page, published_revision: 7 }],
}) }));
assert(document.querySelector("dialog").textContent.includes("Change set conflict"));
withText("Cancel").click();
assert([...document.querySelectorAll("main label")].some(label => label.textContent.trim() === "Providence" && label.querySelector("input")));
withText("Turn on Full Editorial Provenance").click();
assert.match(document.querySelector("dialog").textContent, /Every keystroke.*Think before you type.*Never enter passwords/);
withText("I understand. Turn on").click();
await new Promise((resolve) => setImmediate(resolve));
assert.deepEqual(policyChanges, [true]);
const activeEpoch = policy.epoch;

phoneLayout.matches = false;
await navigate("#pages/" + page);
const content = document.querySelector(".ProseMirror");
const indicator = document.getElementById(content.getAttribute("aria-describedby"));
assert(indicator && !indicator.hidden);
for (const key of ["X", "Backspace"]) content.dispatchEvent(new window.KeyboardEvent("keydown", { key, bubbles:true }));
find("Insert table").click();
await navigate("#settings");
withText("Turn off Full Editorial Provenance").click();
document.querySelector("dialog button.primary").click();
await new Promise((resolve) => setImmediate(resolve));
assert.deepEqual(policyChanges, [true, false]);
assert.equal(editorialBatches.length, 1);
assert.equal(editorialBatches[0].epoch, activeEpoch);
assert.deepEqual(editorialBatches[0].events.filter(event => event.type === "key").map(event => event.key), ["X", "Backspace"]);
assert(editorialBatches[0].events.some(event => event.type === "html_steps"));

await navigate("#pages/" + page);
const offEditor = document.querySelector(".ProseMirror");
assert(!offEditor.hasAttribute("aria-describedby"));
assert([...document.querySelectorAll("[data-provenance-indicator]")].every(node => node.hidden));
offEditor.dispatchEvent(new window.KeyboardEvent("keydown", { key:"Z", bubbles:true }));
withText("Save to change set").click();
await new Promise((resolve) => setImmediate(resolve));
assert.equal(editorialBatches.length, 1);

placementTest = true;
await navigate("#pages/" + secondPlacementPage);
withText("Add a widget").click();
const placeDialog = document.querySelector("dialog");
labeled(placeDialog, "Existing widget identity").value = "widget:" + widget;
withText("Place existing widget").click();
await new Promise(resolve => setImmediate(resolve));
withText("Save to change set").click();
await new Promise(resolve => setImmediate(resolve));
const locationWidget = saved.edits[0].value.rows[0][0];
assert.equal(locationWidget.id, widget);
assert.notEqual(locationWidget.placement, widget);

await navigate("#pages/" + linksPage);
withText("Add link").click();
const chooser = document.querySelector("dialog");
assert.equal(chooser.querySelectorAll('[data-link-destination^="placement:"]').length, 0);
const widgetsBranch = await expandBranch(chooser, "widgets");
const calendars = await expandBranch(widgetsBranch, "widgets/calendar");
assert.equal(calendars.querySelectorAll('[data-link-branch^="widget:"]').length, 20);
assert.equal(calendars.querySelectorAll("[data-link-destination]").length, 0);
const meeting = await expandBranch(calendars, "widget:" + meetings.at(-1).id);
assert.equal(meeting.querySelectorAll("[data-link-destination]").length, 4);
const searchTree = labeled(chooser, "Search linkable items");
const filterTree = value => {
  searchTree.value = value;
  searchTree.dispatchEvent(new window.Event("input"));
};
filterTree("public meeting 20 south");
const matches = chooser.querySelectorAll("[data-link-destination]");
assert.equal(matches.length, 1);
assert.match(matches[0].textContent, /South Hall/);
filterTree("no such meeting");
assert.match(chooser.querySelector(".destination-tree").textContent, /No matching destinations/);
filterTree("");
const contentBranch = await expandBranch(chooser, "widgets/content");
const places = await expandBranch(contentBranch, "widget:" + widget);
assert(places.querySelector(`[data-link-destination="placement:${widget}"]`).textContent.includes("Town home"));
const selectedPlacement = places.querySelector(`[data-link-destination="placement:${locationWidget.placement}"]`);
assert(selectedPlacement.textContent.includes("Community"));
selectedPlacement.click();
assert.match(chooser.querySelector("[data-selected-destination]").textContent, /Widgets.*Content.*Introduction.*Community/);
chooser.querySelector('button[type="submit"]').click();
await new Promise(resolve => setImmediate(resolve));
withText("Save to change set").click();
await new Promise(resolve => setImmediate(resolve));
assert.equal(saved.edits[0].value.rows[0][0].links[0].target, "placement:" + locationWidget.placement);
withText("Edit").click();
assert.equal(document.querySelector('dialog [aria-pressed="true"][data-link-destination]').dataset.linkDestination,
  "placement:" + locationWidget.placement);
withText("Cancel").click();

await navigate("#pages/" + secondPlacementPage);
document.querySelector(".widget-card button[aria-label^=Remove]").click();
await new Promise(resolve => setImmediate(resolve));
const repair = document.querySelector("dialog");
assert.match(repair.textContent, /Repair incoming widget links.*Resources/);
const affected = repair.querySelector('a[target="_blank"]');
assert.equal(affected.getAttribute("href"), "/?draft=" + draft + "#pages/" + linksPage);
const replacement = labeled(repair, "Replacement placement");
replacement.value = "placement:" + widget;
replacement.dispatchEvent(new window.Event("change"));
withText("Replace incoming links and remove").click();
await new Promise(resolve => setImmediate(resolve));
withText("Save to change set").click();
await new Promise(resolve => setImmediate(resolve));
assert.deepEqual(saved.edits.find(edit => edit.target === secondPlacementPage).value.rows, []);
assert.equal(saved.edits.find(edit => edit.target === linksPage).value.rows[0][0].links[0].target, "placement:" + widget);

withText("Add a widget").click();
document.querySelector("dialog select").value = "service_guide";
document.querySelector("dialog button.primary").click();
await new Promise(resolve => setImmediate(resolve));
const guide = document.querySelector(".widget-settings");
const enter = (control, value) => {
  control.value = value;
  control.dispatchEvent(new window.Event("input", { bubbles: true }));
};
enter(labeled(guide, "Widget title"), "Get a dog license");
enter(labeled(guide, "Responsible office"), "Town Clerk");
withText("Add requirement").click();
enter(labeled(guide, "Requirement"), "Proof of vaccination");
withText("Add step").click();
enter(labeled(guide, "Step title"), "Submit the application");
withText("Add step").click();
const steps = guide.querySelector("ol");
enter(labeled(steps.lastElementChild, "Step title"), "Gather your paperwork");
[...steps.lastElementChild.querySelectorAll("button")].find(button => button.textContent === "Up").click();
withText("Add action").click();
const actionDialog = document.querySelector("dialog");
enter(labeled(actionDialog, "Link label"), "Email the clerk");
enter(labeled(actionDialog, "Use a URL or contact address"), "mailto:clerk@example.test");
actionDialog.querySelector('button[type="submit"]').click();
await new Promise(resolve => setImmediate(resolve));
withText("Save to change set").click();
await new Promise(resolve => setImmediate(resolve));
const service = saved.edits.find(edit => edit.target === secondPlacementPage).value.rows[0][0];
assert.equal(service.type, "service_guide");
assert.equal(service.office.en, "Town Clerk");
assert.equal(service.requirements[0].en, "Proof of vaccination");
assert.deepEqual(service.steps.map(step => step.title.en), ["Gather your paperwork", "Submit the application"]);
assert.equal(service.actions[0].target, "mailto:clerk@example.test");

await navigate("#pages/" + linksPage);
withText("Add link").click();
const guidePicker = document.querySelector("dialog");
const guideWidgets = await expandBranch(guidePicker, "widgets");
const serviceGuides = await expandBranch(guideWidgets, "widgets/service_guide");
const licensing = await expandBranch(serviceGuides, "widget:" + service.id);
assert.match(licensing.querySelector('[data-link-destination="placement:' + service.id + '"]').textContent, /Community/);
withText("Cancel").click();
await navigate("#pages/" + meetingPages[0].id);
const calendarView = labeled(document.querySelector("main"), "Default calendar view");
assert.equal(calendarView.value, "list");
const choices = [...calendarView.closest("details").querySelectorAll("fieldset")].find(f => f.querySelector("legend")?.textContent === "Calendars to display");
const [roads, water] = choices.querySelectorAll("input");
roads.click();
assert.equal(roads.disabled, true);
water.click();
assert.equal(roads.disabled, false);
calendarView.value = "month";
calendarView.dispatchEvent(new window.Event("change"));
withText("Save to change set").click();
await new Promise(resolve => setImmediate(resolve));
assert.equal(saved.edits[0].value.rows[0][0].calendar_month_view, true);
assert.deepEqual(saved.edits[0].value.rows[0][0].calendar_sources, Object.keys(sharedCalendars));
console.log("Admin layout, editor, ordinances, AI controls, staff roles, emergency publishing, provenance, placement repairs, and Service Guides passed.");

withText("Add a widget").click();
document.querySelector("dialog select").value = "layout:feature_grid";
document.querySelector("dialog button.primary").click();
await new Promise(resolve => setImmediate(resolve));
const gridEditor = [...document.querySelectorAll(".widget-settings")].at(-1);
enter(labeled(gridEditor,"Section anchor"),"local-services");
const addFeature = [...gridEditor.querySelectorAll("button")].find(b=>b.textContent==="Add block");
addFeature.click();
assert.equal(gridEditor.querySelectorAll(".block-editor[open]").length,1);
const feature = gridEditor.querySelector(".block-editor[open]");
const heading = feature.querySelector(".block-editor");
heading.open = true;
heading.dispatchEvent(new window.Event("toggle"));
enter(heading.querySelector("textarea"),"Town services");
const templateControl=labeled(document.querySelector("main"),"Template");
templateControl.value="landing";
templateControl.dispatchEvent(new window.Event("change"));
enter(labeled(document.querySelector("main"),"Public path for this language"),"/services.html");
withText("Save to change set").click();
await new Promise(resolve => setImmediate(resolve));
const editedPage=saved.edits[0].value;
assert.equal(editedPage.presentation.template,"landing");
assert.equal(editedPage.presentation.paths.en,"/services.html");
const block=editedPage.rows.at(-1)[0].block;
assert.equal(block.kind,"feature_grid");
assert.equal(block.anchor,"local-services");
assert.equal(block.children.length,4);
assert.equal(block.children.at(-1).children[0].text.en,"Town services");
