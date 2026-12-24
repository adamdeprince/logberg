import vocabulary from "./layout.json";

export const presets = {
  section:"Section", columns:"Columns", hero:"Illustrated banner", feature_grid:"Feature grid",
  disclosures:"Disclosure group", table:"Structured table", definition_list:"Definition list",
  image:"Image or illustration", announcement_strip:"Announcement strip", header:"Site header",
  footer:"Site footer", contact:"Contact section", article:"Article",
};
const name = kind => presets[kind] || kind.replaceAll("_", " ").replace(/^./, c=>c.toUpperCase());
export function newBlock(kind, lang) {
  const block = (kind, style="", ...children) => ({kind, ...(style && {style:style.split(" ")}), children});
  const copy = (kind,value,style) => ({...block(kind,style),text:{[lang]:value}});
  const action = (label,style) => ({...copy("link",label,style),target:"/"});
  const create = k => newBlock(k,lang);
  switch(kind) {
    case "section": return block(kind,"wrap section",create("heading"),create("paragraph"));
    case "columns": return block(kind,"",create("column"),create("column"));
    case "column": return block(kind,"",create("paragraph"));
    case "hero": return block(kind,"hero wrap",block("group","hero-copy",
      copy("paragraph","Introduction","eyebrow"),create("title"),copy("paragraph","Lead","hero-intro"),
      copy("paragraph","Description","hero-description"),block("group","hero-actions",
        action("Get started","button primary"),action("Learn more","button secondary"))),block("image","town"));
    case "feature_grid": return block(kind,"feature-grid",create("feature"),create("feature"),create("feature"));
    case "feature": return block(kind,"feature",create("subheading"),create("paragraph"));
    case "disclosures": return block("section","wrap section",create("heading"),create("disclosure"));
    case "disclosure": return block(kind,"",create("summary"),create("paragraph"));
    case "table": return block("group","layout-auto",block("table","rates",copy("caption","Table title"),
      block("table_head","",block("row","",copy("heading_cell","Item"),copy("heading_cell","Value"))),
      block("table_body","",create("row"))));
    case "row": return block(kind,"",{...copy("heading_cell","Item"),scope:"row"},copy("cell","Value"));
    case "definition_list": return block(kind,"",create("term"),create("definition"));
    case "announcement_strip": return block(kind,"promise-strip",block("group","wrap promise-inner",
      action("Announcement"),{...copy("span","★"),ornamental:true},copy("span","Message")));
    case "header": return {...block(kind,"site-header",block("group","wrap header-inner",
      action("Website name","wordmark"),block("navigation","",action("Home"),block("languages","languages")))),region:"before"};
    case "footer": return {...block(kind,"site-footer",block("group","wrap footer-inner",create("paragraph"),create("navigation"))),region:"after"};
    case "navigation": return block(kind,"",action("Home"));
    case "contact": return block(kind,"wrap section contact",block("group","",create("heading"),create("paragraph")),
      block("address","",copy("paragraph","Office"),{...action("Email"),target:"mailto:office@example.org"}));
    case "article": return block(kind,"",create("title"),copy("paragraph","Introduction","feature-lead"),create("paragraph"));
    case "list": return block(kind,"",create("item"));
    case "link": return action("Link");
    case "image": return block(kind,"layout-wide");
    case "widget": case "break": case "group": case "address": case "table_body": case "table_head": return block(kind);
    case "languages": return block(kind,"languages");
    default: return copy(kind,name(kind));
  }
}
export function* walkBlocks(block) {
  if (!block) return;
  yield block;
  for(const child of block.children || []) yield* walkBlocks(child);
}

// Mount controls as the editor opens each branch, including large tables.
export function layoutEditor(widget,page,lang,changed,ui) {
  const {element,stack,row,field,input,button,choose,localizedField,titleOf,chooseLink,assetDialog,placementId,replace}=ui;
  const inline=["text","link","bold","italic","superscript","citation","span","break","code","image"];
  const items = ["paragraph","heading","subheading","quote","title","section","group","columns","column","widget","disclosure",
    "feature_grid","feature","table","definition_list","term","definition","navigation","address","list","languages",...inline];
  const allowed = {
    table:["caption","table_head","table_body"],table_head:["row"],table_body:["row"],row:["heading_cell","cell"],
    list:["item"],columns:["column"],definition_list:["term","definition","group"],feature_grid:["feature"],
    disclosure:items.filter(i=>i!=="title"), link:inline.filter(i=>i!=="link"),
    ...Object.fromEntries(["heading","subheading","title","paragraph","summary","heading_cell","cell","term","span","bold","italic"].map(k=>[k,inline])),
  };
  const select = (b,key,options,defaultValue="") => {
    const control=choose(options,b[key]??defaultValue);
    control.onchange=()=>{b[key]=control.value;changed();};
    return control;
  };
  const string = (b,key,label) => {
    const control=input({value:b[key],oninput:()=>{b[key]=control.value;changed();}});
    return field(label,control);
  };
  const check=(b,key,label)=> {
    const control=input({type:"checkbox",checked:b[key],onchange:()=>{b[key]=control.checked;changed();}});
    return element("label",{},control," "+label);
  };
  function dimension(b,key,label,required=false){
    const control=input({type:"number",min:1,step:1,required,value:b[key]});
    control.onchange=()=>{
      if(!control.reportValidity())return;
      if(control.value) b[key]=control.valueAsNumber;
      else delete b[key];
      changed();
    };
    return field(label,control);
  }
  function controls(b,root=false){
    const box=stack();
    if(root) box.append(field("Page region",select(b,"region",[["","Main"],["before","Header"],["after","After main / footer"]])));
    if(b.kind==="widget"){
      const options=page.rows.flat().filter(w=>w.type!=="layout").map(w=>[placementId(w),titleOf(w.title,lang)||w.type]);
      box.append(field("Place a widget from this page",select(b,"target",[["","Select a widget"],...options])));
      return box;
    }
    if(b.kind==="image"){
      const preview=stack();
      const paint=()=>replace(preview,b.asset && element("img",{class:"asset-preview",src:"/media/"+b.asset,alt:titleOf(b.alt,lang)}),
        button(b.asset?"Replace image":"Add image",async()=>{
          const chosen=await assetDialog(lang,{imageOnly:true});
          if(!chosen)return;
          b.asset=chosen.asset; b.decorative=chosen.accessibility.mode==="decorative";
          b.alt=chosen.accessibility.description || {};
          delete b.variants;delete b.width;delete b.height;delete b.sizes;
          if(chosen.display_width)b.width=chosen.display_width;
          paint();changed();
        }),check(b,"decorative","Decorative image"),localizedField("Image description",b.alt||={},lang),
        row(dimension(b,"width","Width in pixels"),dimension(b,"height","Height in pixels")),
        b.asset && string(b,"sizes","Responsive image sizes"),
        (b.variants||[]).map((variant,i)=>row(
          element("img",{class:"asset-preview",src:"/media/"+variant.asset,alt:""}),
          dimension(variant,"width","Source width in pixels",true),
          button("Remove source",()=>{b.variants.splice(i,1);paint();changed();})
        )),
        b.asset && button("Add image source",async()=>{
          // The alt text describes the whole picture, including its alternate resolutions.
          const chosen=await assetDialog(lang,{imageOnly:true,imageSource:true});
          if(!chosen)return;
          const img=element("img",{src:"/media/"+chosen.asset});
          await img.decode();
          (b.variants||=[]).push({asset:chosen.asset,width:img.naturalWidth});
          paint();changed();
        }));
      paint();
      box.append(preview,field("Loading",select(b,"priority",[["auto","Automatic"],["high","High priority"],["lazy","Lazy"]],"auto")));
    }
    const copy=stack();
    const paintCopy=()=>replace(copy,localizedField("Text",b.text||={},lang,{multiline:true}));
    if(b.text || b.kind==="text" || (b.kind==="link" && !b.children?.length)){paintCopy();box.append(copy);}
    if(b.kind==="text" || b.kind==="break")return box;
    if(b.kind==="link"){
      const target=stack();
      const paint=()=>replace(target,string(b,"target","Destination"),button("Choose destination",async()=>{
        const chosen=await chooseLink(lang,titleOf(b.text,lang),b.target);
        if(!chosen)return;
        b.target=chosen.target;
        if(!b.children?.length){(b.text||={})[lang]=chosen.label;paintCopy();}
        paint();changed();
      }));
      paint();box.append(target);
    }
    if(b.kind==="disclosure")box.append(check(b,"modal","Open in a dialog when available"),string(b,"accordion","Accordion group"));
    if(b.kind==="heading_cell")box.append(field("Heading scope",select(b,"scope",[["","Automatic"],["col","Column"],["row","Row"]])));
    if(["cell","heading_cell"].includes(b.kind)){
      const span=input({type:"number",min:1,value:b.span||1,onchange:()=>{if(span.reportValidity()){b.span=span.valueAsNumber;changed();}}});
      box.append(field("Column span",span));
    }
    const settings=element("details",{},element("summary",{},"Appearance and accessibility"));
    const look=stack(string(b,"anchor","Section anchor"),localizedField("Accessible label",b.label||={},lang));
    look.append(string(b,"labelled_by","Labelled by section ID"),string(b,"described_by","Described by section ID"),
      check(b,"focus","Allow focus after navigation"));
    if(["columns","group","section","hero","contact","feature_grid"].includes(b.kind)){
      const weights=input({value:(b.columns||[]).join(" "),placeholder:"2 1",oninput:()=>{
        const cols=weights.value.trim().split(/\s+/).filter(Boolean).map(Number);
        weights.setCustomValidity(cols.every(n=>Number.isFinite(n)&&n>0)?"":"Use positive numbers separated by spaces.");
        if(weights.reportValidity()){b.columns=cols;changed();}
      }});
      look.append(field("Column proportions (blank for automatic)",weights));
    }
    if(b.children?.some(c=>c.kind==="table")){
      const modes=[["layout-auto","Automatic"],["layout-stack","Stack on small screens"],["layout-scroll","Horizontal scrolling"]];
      const mode=choose(modes,modes.find(([v])=>b.style?.includes(v))?.[0]||"layout-auto");
      mode.onchange=()=>{
        b.style=(b.style||[]).filter(s=>!modes.some(([v])=>s===v));
        b.style.push(mode.value);paintStyles();changed();
      };
      look.append(field("Table layout",mode));
    }
    const styles=stack();
    function paintStyles(){
      const options=vocabulary.styles.filter(s=>!b.style?.includes(s)).sort((a,b)=>Number(!a.startsWith("layout-"))-Number(!b.startsWith("layout-")));
      const pick=choose(options.map(s=>[s,s.replace(/^layout-/,"").replaceAll("-"," ")]),options[0]);
      replace(styles,row((b.style||[]).map((s,i)=>button("× "+s,()=>{b.style.splice(i,1);paintStyles();changed();}))),
        row(field("Style preset",pick),button("Apply",()=>{if(pick.value)(b.style||=[]).push(pick.value);paintStyles();changed();})));
    }
    paintStyles();look.append(styles);settings.append(look);box.append(settings);
    if(["image","languages", "code","citation","superscript"].includes(b.kind)) return box;
    const list=stack();
    const children=b.children||=[];
    const options=allowed[b.kind]||items;
    const pick=choose(options.map(k=>[k,name(k)]),options[0]);
    function move(i,j){
      [children[i],children[j]]=[children[j],children[i]];
      if(b.columns?.length===children.length) [b.columns[i],b.columns[j]]=[b.columns[j],b.columns[i]];
      paint();changed();
    }
    function paint(open){
      replace(list,children.map((child,i)=>{
        const label=[...walkBlocks(child)].map(c=>titleOf(c.text,lang)).find(Boolean);
        const branch=element("details",{class:"block-editor"},element("summary",{},name(child.kind)+(label?" · "+label:"")));
        const mount=()=>{
          if(!branch.open||branch.childElementCount!==1)return;
          const fixed=child.kind==="summary";
          branch.append(row(button("Up",()=>move(i,i-1),{disabled:fixed||!i||children[i-1].kind==="summary"}),
            button("Down",()=>move(i,i+1),{disabled:fixed||i===children.length-1}),
            button("Remove",()=>{children.splice(i,1);b.columns?.splice(i,1);paint();changed();},{disabled:fixed})),
            controls(child));
        };
        branch.ontoggle=mount;
        if(child===open){branch.open=true;mount();}
        return branch;
      }));
    }
    paint();
    box.append(list,row(field("New block",pick),button("Add block",()=>{
      const child=newBlock(pick.value,lang);
      children.push(child);
      if(b.columns?.length)b.columns.push(1);
      paint(child);changed();
    })));
    return box;
  }
  return controls(widget.block,true);
}
