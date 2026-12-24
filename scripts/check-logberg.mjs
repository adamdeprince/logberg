// Usage: node scripts/check-logberg.mjs http://127.0.0.1:3294
// Check an initialized CMS site independently of the archived static pages.
import { checkImplementation } from "./check-implementation.mjs";
import { checkHistory } from "./check-public-history.mjs";
import { spawn } from "node:child_process";
import { writeFileSync, mkdtempSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { strict as assert } from "node:assert";
const origin = new URL(process.argv[2]);
const profile = mkdtempSync(join(tmpdir(),"logberg-check-"));
const chrome = spawn(process.env.CHROME || (process.platform === "darwin" ?
  "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome" : "google-chrome"),
  ["--headless=new","--disable-gpu","--run-all-compositor-stages-before-draw","--disable-background-networking","--no-first-run","--disable-extensions","--hide-scrollbars",
    "--user-data-dir="+profile,"--remote-debugging-pipe","about:blank"],{stdio:["ignore","ignore","ignore","pipe","pipe"]});
let sequence=0, pending="", sessionId;
const calls=new Map();
const send=(method,params={})=>new Promise((resolve,reject)=>{
  const id=++sequence;
  calls.set(id,{resolve,reject});
  chrome.stdio[3].write(JSON.stringify({method,params,id,sessionId})+"\0");
});
chrome.stdio[4].setEncoding("utf8").on("data",chunk=>{
  pending+=chunk;
  let i;
  while ((i=pending.indexOf("\0"))>=0) {
    const msg=JSON.parse(pending.slice(0,i));
    pending=pending.slice(i+1);
    const call=calls.get(msg.id);
    if (call) {
      calls.delete(msg.id);
      if(msg.error) call.reject(new Error(msg.error.message));
      else call.resolve(msg.result);
    }
  }
});
chrome.on("exit",()=>{
  for (const call of calls.values()) call.reject(new Error("Browser closed"));
  rmSync(profile,{recursive:true,force:true});
});
async function evaluate(expression) {
  const {result,exceptionDetails}=await send("Runtime.evaluate",{expression,awaitPromise:true,returnByValue:true});
  if(exceptionDetails)throw new Error(exceptionDetails.exception.description);
  return result.value;
}
async function screenshot(width){
  const height=await evaluate("document.documentElement.scrollHeight");
  const result=await send("Page.captureScreenshot",{format:"png",captureBeyondViewport:true,clip:{x:0,y:0,width,height,scale:1}});
  return result.data;
}
async function inspect(url){
  const result=await send("Page.navigate",{url});
  if(result.errorText) throw new Error(url+" "+result.errorText);
  await evaluate(`(async()=>{
    if (document.readyState!=="complete") await new Promise(r=>addEventListener("load",r,{once:true}));
    await Promise.all([...document.images].map(i=>{i.loading="eager";return i.decode()}));
    await document.fonts.ready;
    await new Promise(r=>requestAnimationFrame(()=>requestAnimationFrame(r)));
  })()`);
  return evaluate(`({
    title:document.title,lang:document.documentElement.lang,
    width:document.documentElement.scrollWidth,
    heading:document.querySelector("h1")?.innerText,
    imprint:document.querySelector(".imprint p")?.innerText,
    links:[...document.querySelectorAll(".site-resources a")].map(a=>a.getAttribute("href")),
    fontOrigins:[...new Set(performance.getEntriesByType("resource").filter(f=>/\\.woff2?$/.test(f.name)).map(f=>new URL(f.name).origin))],
    rates:(()=>{
      const layout=document.querySelector(".pricing-layout");
      if(!layout)return null;
      const [left,right]=[...layout.children].map(c=>c.lastElementChild.getBoundingClientRect());
      const link=document.querySelector("#traffic-link a").getBoundingClientRect();
      const statement=document.querySelector("#traffic-link strong").getBoundingClientRect();
      return {bottom:Math.abs(left.bottom-right.bottom),adjacent:link.right<=statement.left && link.bottom>statement.top && link.top<statement.bottom};
    })(),
    priceWidth:[...document.querySelectorAll(".price-stories dl > div")].every(el => el.offsetWidth === el.parentElement.offsetWidth),
    traffic:document.querySelector("#traffic-link a")?.getAttribute("href"),
    sample:document.querySelectorAll(".traffic-example tbody tr").length,
    live:document.querySelectorAll(".traffic-live [data-counter]").length,
    guides:[...document.querySelectorAll("#documents a[href^='/documents/']")].map(a=>a.href),
    styles:[...document.styleSheets].map(s=>s.href)
  })`);
}
try {
  const {targetId}=await send("Target.createTarget",{url:"about:blank"});
  ({sessionId}=await send("Target.attachToTarget",{targetId,flatten:true}));
  await send("Page.enable");
  const {pages,after}=JSON.parse(readFileSync("demos/logberg/site.json"));
  const traffic=pages.find(p=>p.slug==="traffic");
  const docs=pages.find(p=>p.slug==="documentation");
  const audit=pages.find(p=>p.slug==="independent-audit");
  const note=after.find(b=>b.kind==="footer").children[0].children.find(b=>b.style?.includes("imprint")).children[0].text;
  const resources=new Set();
  for(const width of [390,948,960,1440]){
    await send("Emulation.setDeviceMetricsOverride",{width,height:1000,deviceScaleFactor:1,mobile:false});
    let count=0;
    for(const page of pages) for(const [lang,path] of Object.entries(page.presentation.paths)){
      const view=await inspect(new URL(path,origin).href);
      assert.equal(view.lang,lang,path);
      assert.equal(view.title,page.title[lang],path);
      assert(view.heading,path);
      assert(view.width<=width,path+" overflows "+width+" at "+view.width);
      assert.equal(view.imprint,note[lang],path);
      const article=audit.presentation.paths[lang];
      assert.deepEqual(view.links,[docs.presentation.paths[lang],article,"/trust?lang="+lang,"/exports?lang="+lang],path);
      assert(view.styles.includes(new URL("/assets/logberg.css",origin).href),path);
      assert.equal(view.guides.length,page===docs?3:0,path);
      assert.equal(await evaluate('document.querySelectorAll(".site-header a").length > 0 && [...document.querySelectorAll(".site-header a")].some(a=>a.getAttribute("href")==='+JSON.stringify(docs.presentation.paths[lang])+')'),true,path);
      if(page===audit)assert.equal(await evaluate('document.querySelector("#documents a").getAttribute("href")'),docs.presentation.paths[lang]);
      if(page===audit || page.slug==="home"){
        assert.equal(view.traffic,traffic.presentation.paths[lang],path);
        assert.equal(view.live,0,path);
        assert(view.priceWidth,path+" pricing column too narrow");
      }
      if(page.slug==="home"){
        const story=page.blocks.find(b=>b.kind==="hero").children.find(b=>b.anchor==="law-rock");
        assert.deepEqual(await evaluate('[...document.querySelectorAll("#law-rock p")].map(p=>p.textContent)'),
          story.children.map(p=>p.text[lang]),path);
        assert.equal(await evaluate('document.querySelector("h1").textContent'),"Lögberg",path);
        assert.deepEqual(view.fontOrigins,[origin.origin],path);
        if(width>832){
          assert(view.rates.adjacent,path+" traffic link detached from the records statement");
          assert(view.rates.bottom<1,path+" rate column difference "+view.rates.bottom);
        }
      }
      if(page===traffic){
        assert.equal(view.live,4,path);
        assert.equal(view.sample,7,path);
      }
      for(const link of [...view.links,...view.guides])resources.add(new URL(link,origin).href);
      if(process.env.SCREENSHOT_DIR && lang==="en" && (page===traffic || page===audit || page.slug==="home")){
        writeFileSync(join(process.env.SCREENSHOT_DIR,width+"-"+page.slug+".png"),Buffer.from(await screenshot(width),"base64"));
      }
      count++;
    }
    console.log(width+"px",count,"editions checked");
  }
  // Follow the same links visitors use. Example numbers never enter the
  // real archive, and the document and original addresses stay independent.
  const report = new URL(traffic.presentation.paths.en,origin);
  await inspect(report.href);
  const follow = async selector => {
    const url=await evaluate(`document.querySelector(${JSON.stringify(selector)})?.href`);
    assert(url,selector);
    await inspect(url);
  };
  await follow(".document-traffic nav a:last-child");
  assert(await evaluate('!!document.querySelector(".traffic-fiction")'));
  await follow(".document-traffic tbody tr th > a");
  assert.equal(await evaluate('document.querySelectorAll(".document-traffic tbody tr").length'),7);
  assert.equal(await evaluate('document.querySelectorAll(".document-traffic a[href^=\'/documents/\']").length'),2);
  await follow(".document-traffic tbody a");
  assert.equal(await evaluate('document.querySelectorAll(".document-traffic tbody tr").length'),3);
  await follow(".document-traffic nav a:first-child");
  assert(await evaluate('!document.querySelector(".traffic-fiction")'));
  console.log("Document traffic, sample week, individual documents and days checked");
  for (const license of ["OFL-NotoSans.txt","OFL-SourceSerif4.md"]) {
    const res=await fetch(new URL("/assets/fonts/"+license,origin));
    assert(res.ok,license);
    assert((await res.text()).includes("SIL OPEN FONT LICENSE Version 1.1"),license);
  }
  for(const url of resources){
    const response=await fetch(url);
    assert(response.ok,url);
    const body=await response.text();
    if(new URL(url).pathname.startsWith("/documents/")){
      assert(body.includes("/original") && body.includes('lang="en"'),url);
    }
  }
  await send("Emulation.setEmulatedMedia",{media:"print"});
  for(const path of ["/index.html","/features/independent-audit.html"]){
    await inspect(new URL(path,origin).href);
    assert(await evaluate(`getComputedStyle(document.querySelector(".site-resources")).display==="none" && document.querySelector("main").offsetHeight>0`));
  }
  await send("Emulation.setEmulatedMedia",{media:"screen"});
  await inspect(origin.href);
  assert(await evaluate(`(()=>{const s=document.querySelector(".hero-highlights summary");s.click();const d=document.querySelector(".highlight-dialog");const ok=d.open && d.querySelector(".dialog-copy a");d.close();return !!ok})()`));
  console.log("Document links, site resources, print layout and dialog checks passed");
  await checkImplementation({origin,send,evaluate,inspect,pages});
  await checkHistory({origin,send,evaluate,pages});
} finally {
  if (chrome.exitCode === null && chrome.signalCode === null) {
    sessionId = undefined;
    await send("Browser.close").catch(() => chrome.kill());
  }
}
