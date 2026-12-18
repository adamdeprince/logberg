// Exercise the public page link, enhanced dialog and script-free path in Chrome.
import { strict as assert } from "node:assert";
import { writeFileSync } from "node:fs";
import { join } from "node:path";

export async function checkImplementation({origin,send,evaluate,inspect,pages}) {
  const paths=slug=>pages.find(p=>p.slug===slug).presentation.paths;
  const key=async(key,windowsVirtualKeyCode)=>{
    for(const type of ["rawKeyDown","keyUp"])
      await send("Input.dispatchKeyEvent",{type,key,code:key===" "?"Space":key,windowsVirtualKeyCode});
  };
  const until=async expression=>{
    const deadline=Date.now()+30000;
    while(Date.now()<deadline){
      if(await evaluate(expression))return;
      await new Promise(r=>setTimeout(r,40));
    }
    throw Error(expression);
  };
  const shot=async name=>{
    if(process.env.SCREENSHOT_DIR){
      const {data}=await send("Page.captureScreenshot",{format:"png"});
      writeFileSync(join(process.env.SCREENSHOT_DIR,name+".png"),Buffer.from(data,"base64"));
    }
  };
  const savePrint=async name=>{
    if(process.env.SCREENSHOT_DIR){
      await send("Emulation.setEmulatedMedia",{media:"print"});
      const {data}=await send("Page.printToPDF",{displayHeaderFooter:false});
      await send("Emulation.setEmulatedMedia",{media:"screen"});
      writeFileSync(join(process.env.SCREENSHOT_DIR,name+".pdf"),Buffer.from(data,"base64"));
    }
  };
  for(const width of [1440,390,320]){
    await send("Emulation.setDeviceMetricsOverride",{width,height:900,deviceScaleFactor:1,mobile:false});
    for(const [lang,path] of Object.entries(paths("home"))){
      const home=new URL(path,origin).href;
      const scope=paths("implementation")[lang];
      await inspect(home);
      const link='document.querySelector("#migration-note a[data-modal]")';
      assert.equal(await evaluate(link+'.getAttribute("href")'),scope);
      assert.equal(await evaluate('document.querySelector("main a.button").href'),"https://gullinkambi-vermont.goblinreactor.com/");
      if(lang==="en")await shot(width+"-hero");
      await evaluate(link+'.focus()');
      await key("Enter",13);
      await until('document.querySelector(".highlight-dialog[open] article")!==null');
      assert(await evaluate(`(()=>{
        const d=document.querySelector("dialog[open]");
        return d.querySelector("h2")===document.activeElement &&
          document.activeElement.id===d.getAttribute("aria-labelledby") &&
          d.querySelector("button").offsetHeight>0 &&
          d.querySelector(".dialog-copy > a").getAttribute("href").endsWith(${JSON.stringify(scope)}) &&
          d.querySelectorAll("article li").length===29 && d.scrollWidth<=d.clientWidth &&
          document.documentElement.scrollWidth<=innerWidth
      })()`),lang+" dialog, "+width);
      if(lang==="en")await shot(width+"-scope");
      if(width===1440)await savePrint("dialog-"+lang);
      await key("Tab",9);
      assert(await evaluate('document.activeElement.matches("dialog button:focus-visible,dialog a:focus-visible")'));
      await key("PageDown",34);
      await until('document.querySelector("dialog").scrollTop>0');
      await key("Escape",27);
      await until('!document.querySelector("dialog[open]") && document.activeElement==='+link);
      // Reopen and use the visible close control. A previous fetch must not
      // leave extra copies behind or steal focus from this activation.
      await key("Enter",13);
      await until('document.querySelectorAll("dialog[open] article").length===1');
      await evaluate('document.querySelector("dialog[open] button").focus()');
      await key(" ",32);
      await until('!document.querySelector("dialog[open]") && document.activeElement==='+link);
      // Click the actual on-screen target after scrolling the article to its end.
      await key("Enter",13);
      await until('document.querySelector("dialog[open] article")!==null');
      const close=await evaluate(`(()=>{
        const d=document.querySelector("dialog[open]");
        d.scrollTop=d.scrollHeight;
        const b=d.querySelector(".dialog-heading button");
        const r=b.getBoundingClientRect(), frame=d.getBoundingClientRect();
        const x=r.left+r.width/2, y=r.top+r.height/2;
        return {x,y,label:b.getAttribute("aria-label"),symbol:b.textContent,
          reachable:d.scrollTop>0 && r.width>=44 && r.height>=44 &&
            r.top>=frame.top && r.bottom<=frame.bottom && b.contains(document.elementFromPoint(x,y))};
      })()`);
      assert.equal(close.label,{"en":"Close","es":"Cerrar","fr-CA":"Fermer"}[lang]);
      assert.equal(close.symbol,"×");
      assert(close.reachable,lang+" close button at "+width);
      if(lang==="en")await shot(width+"-scope-end");
      for(const type of ["mousePressed","mouseReleased"])
        await send("Input.dispatchMouseEvent",{type,x:close.x,y:close.y,button:"left",clickCount:1});
      await until('!document.querySelector("dialog[open]") && document.activeElement==='+link);
      await send("Emulation.setScriptExecutionDisabled",{value:true});
      await send("Page.navigate",{url:home});
      await until('document.readyState==="complete" && !!'+link);
      await evaluate(link+'.focus()');
      await key("Enter",13);
      await until('location.pathname==='+JSON.stringify(scope)+' && document.readyState==="complete"');
      assert(await evaluate('document.querySelectorAll("main article li").length===29 && document.documentElement.scrollWidth<=innerWidth'));
      if(width===1440)await savePrint("scope-"+lang);
      await send("Emulation.setScriptExecutionDisabled",{value:false});
    }
    if(process.env.TOWN_ORIGIN){
      await send("Emulation.setScriptExecutionDisabled",{value:true});
      for(const q of ["selectboard","sno+plowing"]){
        const url=new URL("/search?q="+q,process.env.TOWN_ORIGIN).href;
        await send("Page.navigate",{url});
        await until('location.href==='+JSON.stringify(url)+' && document.readyState==="complete"');
        assert(await evaluate('document.querySelector("a .result-metadata time") && document.documentElement.scrollWidth<=innerWidth'));
        if(q==="sno+plowing")assert(await evaluate('document.querySelector("main").textContent.includes("town plow")'));
        await shot(width+"-"+q);
        await evaluate('document.querySelector(".result-metadata").closest("a").focus()');
        await key("Enter",13);
        await until('location.pathname!=="/search" && document.readyState==="complete" && !!document.querySelector("main h1")');
      }
      await send("Emulation.setScriptExecutionDisabled",{value:false});
    }
    console.log(width+"px implementation links, modal keyboard and script-free checks passed");
  }
}
