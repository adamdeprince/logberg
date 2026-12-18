// Run from check-sovereignty.mjs with a fresh public site or its published copy.
// CDP evaluates test observations in the inspector while page scripts stay disabled.
import { strict as assert } from "node:assert";
import { writeFileSync } from "node:fs";
import { join } from "node:path";

export async function checkHistory({origin,send,evaluate,pages}) {
  await send("Emulation.setScriptExecutionDisabled",{value:true});
  const home=pages.find(p=>p.slug==="home").presentation.paths;
  const docs=pages.find(p=>p.slug==="documentation").presentation.paths;
  const reports=pages.find(p=>p.slug==="traffic").presentation.paths;
  const key=async (key,code)=>{
    for(const type of ["rawKeyDown","keyUp"])
      await send("Input.dispatchKeyEvent",{type,key,code:key===" "?"Space":key,windowsVirtualKeyCode:code});
  };
  const ready=async()=> {
    const deadline=Date.now()+30000;
    while(Date.now()<deadline){
      if(await evaluate("document.readyState==='complete' && document.fonts.status==='loaded'"))return;
      await new Promise(resolve=>setTimeout(resolve,40));
    }
    throw Error("Page did not finish loading");
  };
  const visit=async(path,width,lang)=>{
    const url=new URL(path,origin);
    assert.equal(url.origin,origin.origin);
    const result=await send("Page.navigate",{url:url.href});
    assert(!result.errorText,result.errorText);
    await ready();
    const report=await evaluate(`({
      lang:document.documentElement.lang,width:document.documentElement.scrollWidth,
      h1:document.querySelectorAll("main h1").length,
      headings:[...document.querySelectorAll("main :is(h1,h2,h3,h4,h5,h6)")].map(h=>Number(h.tagName[1])),
      table:[...document.querySelectorAll("main table")].every(t=>t.querySelector("th")),
      header:!!document.querySelector("header"), footer:!!document.querySelector("footer")
    })`);
    assert.equal(report.lang,lang,path);
    assert(report.width<=width,JSON.stringify({path,width,report}));
    assert.equal(report.h1,1,path);
    assert(report.header && report.footer && report.table,path);
    for(let i=1;i<report.headings.length;i++)
      assert(report.headings[i]<=report.headings[i-1]+1,path+" headings "+report.headings);
  };
  async function capture(name,selector,margin=40){
    if(!process.env.SCREENSHOT_DIR)return;
    if(selector)await evaluate("scrollTo(0,document.querySelector("+JSON.stringify(selector)+").getBoundingClientRect().top+scrollY-"+margin+")");
    await new Promise(resolve=>setTimeout(resolve,100));
    const result=await send("Page.captureScreenshot",{format:"png"});
    writeFileSync(join(process.env.SCREENSHOT_DIR,name+".png"),Buffer.from(result.data,"base64"));
  }
  const contrast=async selector=>{
    const pairs=await evaluate(`[...document.querySelectorAll(${JSON.stringify(selector)})].filter(e=>e.getClientRects().length).map(e=>{
      let bg="transparent";
      for(let p=e;p;p=p.parentElement){
        bg=getComputedStyle(p).backgroundColor;
        if(bg.startsWith("rgb("))break;
      }
      return [bg,getComputedStyle(e).color];
    })`);
    assert(pairs.length>0,selector);
    function luminance(rgb){
      const [r,g,b]=rgb.match(/\d+/g).map(v=>v/255).map(v=>v<=.04045?v/12.92:((v+.055)/1.055)**2.4);
      return .2126*r+.7152*g+.0722*b;
    }
    for(const [bg,fg] of pairs){
      const [a,b]=[luminance(bg),luminance(fg)].sort((a,b)=>a-b);
      assert((b+.05)/(a+.05)>=4.5,selector+" "+bg+" "+fg);
    }
  };
  for(const width of [1280,390,320]){
    await send("Emulation.setDeviceMetricsOverride",{width,height:width===1280?940:844,deviceScaleFactor:1,mobile:false});
    for(const [lang,root] of Object.entries(home)){
      const shot=async (name,...args)=>{
        if(lang==="en" && width!==320)await capture((width===1280?"desktop":"mobile")+"-"+name,...args);
      };
      await visit(root,width,lang);
      const links=await evaluate('[...document.querySelectorAll("#self-hosted a")].map(a=>a.getAttribute("href"))');
      assert.deepEqual(links,["/trust?lang="+lang,"/exports?lang="+lang,reports[lang],"https://github.com/adamdeprince/sovereignty"]);
      await contrast("#self-hosted a,#self-hosted p,#traffic-link strong");
      await shot("homepage","#self-hosted",width===1280?200:110);
      await shot("commitment","#traffic-link",width===1280?300:90);
      await shot("continuity","#availability-title",65);
      await visit(links[0],width,lang);
      await contrast(".integrity p,.integrity summary,.publications a");
      await shot("history");
      await shot("publications",".publications",45);
      const path=await evaluate('document.querySelector(".publications a[href*=\'/page/\']").href');
      assert(path.includes("lang="+lang));
      await visit(path,width,lang);
      await shot("comparison");
      await shot("changes","#change-1",90);
      assert(await evaluate('document.querySelectorAll(".comparison > section[id]").length>0 && !document.querySelector("details [id^=change-]")'));
      assert(await evaluate('[...document.querySelectorAll("ins,del")].every(e=>e.querySelector(".visually-hidden"))'));
      await contrast(".comparison ins,.comparison del,.history-actions a");
      if(width===1280 && lang==="en"){
        await visit(path,width,lang);
        await key("Tab",9);
        assert(await evaluate('document.activeElement.matches(".skip-link:focus-visible")'));
        await key("Enter",13);
        assert(await evaluate('document.activeElement.id==="main"'));
        const focus=async selector=>{
          const visited=new Set();
          while(!await evaluate("document.activeElement.matches("+JSON.stringify(selector)+")")){
            await key("Tab",9);
            const active=await evaluate('({id:[...document.querySelectorAll("*")].indexOf(document.activeElement),outline:getComputedStyle(document.activeElement).outlineStyle})');
            assert(!visited.has(active.id),"Cannot tab to "+selector);
            assert.notEqual(active.outline,"none");
            visited.add(active.id);
          }
        };
        await focus("details.technical summary");
        await key(" ",32);
        assert(await evaluate('document.activeElement.parentElement.open'));
        await key(" ",32);
        await focus("nav a[href='#change-1']");
        await key("Enter",13);
        assert(await evaluate("location.hash==='#change-1' && document.activeElement.id==='change-1'"));
        if(await evaluate("!!document.querySelector('#change-2')")){
          await focus("#change-1 a[href='#change-2']");
          await key("Enter",13);
          assert(await evaluate("document.activeElement.id==='change-2'"));
          await visit(path+"#change-2",width,lang);
          assert(await evaluate('document.querySelector("#change-2").getBoundingClientRect().top<innerHeight'));
        }
        await visit(path+"&full=true",width,lang);
        assert(await evaluate('!document.querySelector(".unchanged:not([open])")'));
        await send("Emulation.setEmulatedMedia",{media:"screen"});
        await evaluate("document.documentElement.style.fontSize='200%'");
        assert(await evaluate('document.documentElement.scrollWidth<=innerWidth'));
      }
      for(const [name,url] of [["downloads",links[1]],["documentation",docs[lang]],["traffic",reports[lang]]]){
        await visit(url,width,lang);
        await shot(name);
        if(name==="documentation"){
          const manuals=await evaluate('[...document.querySelectorAll("#documents a[href^=\'/documents/\']")].map(a=>a.href)');
          assert.equal(manuals.length,3);
          for(const manual of manuals){
            await visit(manual,width,lang);
            assert(await evaluate('document.querySelector("article section[lang=en] h2") && !!document.querySelector("article pre code")'));
            assert(await evaluate('[...document.querySelectorAll("article th")].every(cell=>cell.scope==="col")'));
          }
          await visit("/trust/protocol.html?lang="+lang,width,lang);
          assert.equal(await evaluate('document.querySelectorAll("article table").length'),3);
        }
      }
    }
    console.log(width+"px public history, comparison, downloads, documentation and traffic passed without JavaScript");
  }
}
