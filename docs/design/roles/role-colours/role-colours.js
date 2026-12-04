(function(){
'use strict';
// ---- data (AccentPreset hexes from crates/theme/src/lib.rs; role hues from _shared/mast-tokens.css) ----
var PRESETS=[['Mast','#5b43e8','#8b7cf6'],['Orange','#c2410c','#fb923c'],['Amber','#a16207','#fbbf24'],['Green','#15803d','#4ade80'],['Cyan','#0e7490','#22d3ee'],['Blue','#2563eb','#60a5fa'],['Pink','#be185d','#f472b6']];
var ROLES=[
 {k:'Pinned',n:'Pinned',d:'Chats you pinned to the top',ic:'📌',def:['#5b43e8','#8b7cf6'],defAlpha:1,defB:null},
 {k:'ProjectManager',n:'Project Manager',d:'Runs a whole project',ic:'◆',def:['#0e7490','#22d3ee'],defAlpha:1,defB:null},
 {k:'ItemManager',n:'Item Manager',d:'Runs one work item',ic:'◇',def:['#0e7490','#22d3ee'],defAlpha:.6,defB:null},
 {k:'Coordinator',n:'Coordinator',d:'Dispatches and tracks workers',ic:'⇆',def:['#16a34a','#4ade80'],defAlpha:1,defB:null},
 {k:'SpaceManager',n:'Space Manager',d:'Oversees every project in a Space',ic:'▣',later:true,def:['#0e7490','#22d3ee'],defAlpha:1,defB:['#0e7490','#22d3ee']},
 {k:'MastManager',n:'Mast Manager',d:'Your personal assistant across Spaces',ic:'✦',later:true,def:null,defAlpha:0,defB:null}
];
var LIVE=ROLES.filter(function(r){return !r.later});
var BG={light:'#ffffff',dark:'#060606'};
var S={roles:{},open:null,draft:null,sel:'ProjectManager'};
ROLES.forEach(function(r){S.roles[r.k]={h:{t:'default'},b:{t:'default'}}});

// ---- helpers ----
function app(){return document.documentElement.getAttribute('data-theme')==='dark'?'dark':'light'}
function ai(){return app()==='dark'?1:0}
function wash(){return app()==='dark'?.22:.12}
function esc(s){return String(s).replace(/&/g,'&amp;').replace(/</g,'&lt;')}
function rgb(h){h=h.replace('#','');if(h.length===3)h=h.replace(/./g,'$&$&');return[0,2,4].map(function(i){return parseInt(h.substr(i,2),16)})}
function okHex(v){return /^#([0-9a-f]{3}|[0-9a-f]{6})$/i.test((v||'').trim())}
function norm(v){v=v.trim();if(v[0]!=='#')v='#'+v;return v}
function lum(h){var c=rgb(h).map(function(v){v/=255;return v<=.03928?v/12.92:Math.pow((v+.055)/1.055,2.4)});return .2126*c[0]+.7152*c[1]+.0722*c[2]}
function contrast(a,b){var x=lum(a),y=lum(b);return (Math.max(x,y)+.05)/(Math.min(x,y)+.05)}
function hsl(h){var c=rgb(h).map(function(v){return v/255}),mx=Math.max.apply(0,c),mn=Math.min.apply(0,c),l=(mx+mn)/2,d=mx-mn,s=0,H=0;
 if(d){s=d/(1-Math.abs(2*l-1));if(mx===c[0])H=((c[1]-c[2])/d)%6;else if(mx===c[1])H=(c[2]-c[0])/d+2;else H=(c[0]-c[1])/d+4;H=((H/6)+1)%1}return{h:H,s:s,l:l}}
function hueDist(a,b){var d=Math.abs(hsl(a).h-hsl(b).h);return Math.min(d,1-d)}
function rgba(h,a){var c=rgb(h);return'rgba('+c[0]+','+c[1]+','+c[2]+','+a+')'}
function role(k){return ROLES.filter(function(r){return r.k===k})[0]}
function preset(n){return PRESETS.filter(function(p){return p[0]===n})[0]}

// resolve a channel to {hex} (or null) in the current appearance
function pick(v,defHex){
 if(v.t==='default')return defHex||null;
 if(v.t==='off')return null;
 if(v.t==='preset')return preset(v.p)[1+ai()];
 var l=okHex(v.l)?norm(v.l):'#888888',d=v.same?l:(okHex(v.d)?norm(v.d):'#888888');
 return app()==='dark'?d:l}
function dflt(k){return S.roles[k].h.t==='default'}
function hl(r){var s=S.roles[r.k].h;var h=pick(s,r.def&&r.def[ai()]);if(!h)return null;
 return{hex:h,a:(s.t==='default'?r.defAlpha:1)*wash()}}
function bd(r){var s=S.roles[r.k].b;return pick(s,r.defB&&r.defB[ai()])}
function isDef(k){var s=S.roles[k];return s.h.t==='default'&&s.b.t==='default'}
function label(v){return v.t==='default'?'Theme default':v.t==='off'?'Off':v.t==='preset'?v.p:'Custom'}
function chanLabel(r,ch){var v=S.roles[r.k][ch];
 if(v.t==='custom'){var s=v.same?v.l:v.l+' / '+v.d;return'Custom '+s}return label(v)}

function warnings(){
 var out=[],bg=BG[app()];
 LIVE.forEach(function(r,i){
  var f=hl(r);
  for(var j=0;j<i;j++){var o=hl(LIVE[j]);
   if(!(dflt(r.k)&&dflt(LIVE[j].k))&&f&&o&&hsl(f.hex).s>=.15&&hsl(o.hex).s>=.15&&hueDist(f.hex,o.hex)<.12)
    out.push('<b>'+LIVE[j].n+'</b> and <b>'+r.n+'</b> have highlights close in hue, so they may be hard to tell apart.')}
  var b=bd(r);if(b){var c=contrast(b,bg);if(c<1.5)out.push('The <b>'+r.n+'</b> border is faint against the background ('+c.toFixed(2)+':1, below 1.5:1).')}
 });
 return out}
function warnFor(k){var r=role(k),bg=BG[app()],m=[];var f=hl(r);
 LIVE.forEach(function(o){if(o.k===k)return;var g=hl(o);if(!(dflt(k)&&dflt(o.k))&&f&&g&&hsl(f.hex).s>=.15&&hsl(g.hex).s>=.15&&hueDist(f.hex,g.hex)<.12)m.push('highlight close to '+o.n)});
 var b=bd(r);if(b&&contrast(b,bg)<1.5)m.push('border below 1.5:1');return m}
function warnBlock(){var w=warnings();
 return'<div class="warns">'+(w.length?w.map(function(x){return'<div class="warn"><span>'+x+' <span style="color:var(--muted)">Not blocking.</span></span></div>'}).join(''):'<div class="ok">✓ No warnings: highlights are distinct and borders read against the background.</div>')+'</div>'}

// ---- preview rows (realistic outline) ----
function orow(o){ // {title,sub,chips,hlRole,border,glyph,ind,pin,hot,ro}
 var st='';var f=o.fill,b=o.border;
 if(f)st+='background:'+rgba(f.hex,f.a)+';';
 if(b)st+='border-color:'+b+';';
 return'<div class="orow'+(o.ind?' ind':'')+(o.hot?' hot':'')+'" style="'+st+'"'+(o.k?' data-act="sel" data-role="'+o.k+'"':'')+'>'+
 (o.pin?'<span class="pin" style="color:'+o.pin+'">📌</span>':'<span class="g '+(o.glyph||'')+'"></span>')+
 '<span class="t">'+esc(o.title)+(o.sub?'<small>'+esc(o.sub)+'</small>':'')+'</span>'+
 (o.chips||[]).map(function(c){return'<span class="chip">'+esc(c)+'</span>'}).join('')+'</div>'}
function previewRows(selK){
 var P=role('Pinned'),PM=role('ProjectManager'),IM=role('ItemManager'),CO=role('Coordinator');
 var pinHl=hl(P),pinB=bd(P);
 var pinColour=pinHl?pinHl.hex:S.roles.Pinned.h.t==='off'?null:P.def[ai()];
 var pinBorderRole=S.roles.Pinned.b.t==='default'?P.def[ai()]:pinB; // pinned role row border
 return[
  orow({k:'Pinned',title:'Fix flaky sync test',sub:'Pinned chat',chips:['sonnet-5.5'],fill:pinHl,border:pinB,pin:pinColour||'var(--faint)',hot:selK==='Pinned'}),
  orow({k:'ProjectManager',title:'Billing rewrite',sub:'Project Manager · 3 items running',chips:['opus-5.5'],glyph:'run',fill:hl(PM),border:bd(PM),hot:selK==='ProjectManager'}),
  orow({k:'ItemManager',title:'Invoice export',sub:'Item Manager · waiting on review',chips:['opus-5.5'],ind:1,glyph:'run',fill:hl(IM),border:bd(IM),hot:selK==='ItemManager'}),
  orow({k:'Coordinator',title:'Migrate sessions table',sub:'Coordinator · 2 workers',chips:['sonnet-5.5'],ind:1,glyph:'run',fill:hl(CO),border:bd(CO),hot:selK==='Coordinator'}),
  orow({title:'Draft release notes',sub:'Ordinary chat',chips:['haiku-5.5'],ind:1,glyph:'ok'}),
  orow({title:'Pinned Project Manager: Search revamp',sub:'Role fill + pin border',chips:['opus-5.5'],fill:hl(PM),border:pinBorderRole,pin:pinColour||'var(--faint)'})
 ].join('')}
function previewPanel(cls,selK){return'<div class="pv '+(cls||'')+'"><div class="cap">Live preview · '+(app()==='dark'?'dark':'light')+' appearance</div>'+previewRows(selK)+'</div>'}

// ---- window chrome ----
function chrome(inner){
 return'<div class="win settings"><div class="win-title"><span class="dots"><i></i><i></i><i></i></span><b>Settings</b><span style="width:48px"></span></div><div class="win-body">'+
 '<nav class="snav"><div class="h">Mast</div><div class="i">General</div><div class="i on">Appearance</div><div class="i">Models</div><div class="i">Notifications</div><div class="i">Keyboard</div><div class="h">Workspace</div><div class="i">Spaces</div><div class="i">Roles</div><div class="i">Integrations</div></nav>'+
 '<div class="scontent"><div><h1>Appearance</h1><p class="sub">Theme, accent and how roles look in the outline.</p></div>'+accentRow()+inner+'</div></div></div>'}
function accentRow(){
 return'<div class="card" style="padding:12px 16px;display:flex;align-items:center;gap:14px"><div style="flex:1"><b style="font-size:14px">Accent colour</b><div class="sub" style="margin:0">Used for focus, selection and pinned chats.</div></div>'+
 '<div style="display:flex;gap:8px">'+PRESETS.map(function(p,i){return'<span class="sw'+(i===0?' sel':'')+'" style="--c:'+p[1+ai()]+';cursor:default;width:26px;height:26px"></span>'}).join('')+'</div></div>'}
function note(items){return'<div class="note">'+items+'</div>'}

// ---- swatch controls (B, C) ----
function swatch(k,ch,val,opts){ // val: default|off|preset:Name|custom
 var v=S.roles[k][ch],sel,cls='sw',style='',title='';
 var r=role(k);
 if(val==='default'){sel=v.t==='default';cls+=' def';title='Theme default';
  var d=ch==='h'?(r.def&&r.def[ai()]):(r.defB&&r.defB[ai()]);if(d)style='--c:'+d+';background:linear-gradient(135deg,'+d+' 50%,transparent 50%),repeating-linear-gradient(135deg,var(--raised) 0 5px,var(--bg) 5px 10px)'}
 else if(val==='off'){sel=v.t==='off';cls+=' off';title='Off'}
 else if(val==='custom'){sel=v.t==='custom';cls+=' cust';title='Custom'}
 else{var n=val.split(':')[1],p=preset(n);sel=v.t==='preset'&&v.p===n;style='--c:'+p[1+ai()];title=n}
 var nm=val==='default'?'Default':val==='off'?'Off':val==='custom'?'Custom':title;
 var b='<button class="'+cls+(sel?' sel':'')+'" style="'+style+'" title="'+title+'" aria-label="'+title+'" aria-pressed="'+sel+'" data-act="set" data-role="'+k+'" data-ch="'+ch+'" data-val="'+val+'"></button>';
 return opts&&opts.labels?'<span class="swrap'+(sel?' sel':'')+'">'+b+nm+'</span>':b}
function swatchSet(k,ch,labels){
 var o={labels:labels},h='';
 h+=swatch(k,ch,'default',o);
 if(ch==='b')h+=swatch(k,ch,'off',o);
 if(!labels)h+='<span class="sep"></span>';
 PRESETS.forEach(function(p){h+=swatch(k,ch,'preset:'+p[0],o)});
 if(!labels)h+='<span class="sep"></span>';
 h+=swatch(k,ch,'custom',o);
 return h}
function customEd(k,ch){
 var v=S.roles[k][ch];if(v.t!=='custom')return'';
 function f(id,key,lab){var bad=v[key]&&!okHex(v[key]);var c=okHex(v[key])?norm(v[key]):'transparent';
  return'<label>'+lab+'<span class="hexf"><i style="--c:'+c+'"></i><input data-fid="'+id+'" data-act="hex" data-role="'+k+'" data-ch="'+ch+'" data-key="'+key+'" value="'+esc(v[key])+'" class="'+(bad?'bad':'')+'" spellcheck="false" maxlength="7"></span></label>'}
 var bad=(v.l&&!okHex(v.l))||(!v.same&&v.d&&!okHex(v.d));
 return'<div class="cust-ed">'+f(k+ch+'l','l',v.same?'Light and dark hex':'Light hex')+(v.same?'':f(k+ch+'d','d','Dark hex'))+
 '<span class="tog'+(v.same?' on':'')+'" role="switch" aria-checked="'+v.same+'" tabindex="0" data-act="same" data-role="'+k+'" data-ch="'+ch+'"><i></i>Same for both</span>'+
 (bad?'<span class="err">Enter a hex colour such as #5b43e8.</span>':'')+'</div>'}

// ---- Option A: as built ----
function renderA(){
 var rows=LIVE.map(function(r){
  var btns=['h','b'].map(function(ch){var on=S.open&&S.open.k===r.k&&S.open.ch===ch;
   return'<button class="btn ghost'+(on?' on':'')+'" data-act="open" data-role="'+r.k+'" data-ch="'+ch+'">'+(ch==='h'?'Highlight':'Border')+' · '+chanLabel(r,ch)+'</button>'}).join('');
  var pk='';
  if(S.open&&S.open.k===r.k){var ch=S.open.ch,cur=S.roles[r.k][ch];
   var names=['default'].concat(ch==='b'?['off']:[]).concat(PRESETS.map(function(p){return'preset:'+p[0]}));
   pk='<div class="a-pick"><div class="chs">'+names.map(function(n){var t=n==='default'?'Theme default':n==='off'?'Off':n.split(':')[1];
     var sel=(n==='default'&&cur.t==='default')||(n==='off'&&cur.t==='off')||(n.indexOf('preset:')===0&&cur.t==='preset'&&cur.p===n.split(':')[1]);
     return'<button class="btn ghost'+(sel?' on':'')+'" data-act="set" data-role="'+r.k+'" data-ch="'+ch+'" data-val="'+n+'" data-close="1">'+t+'</button>'}).join('')+
    '<button class="btn ghost'+((cur.t==='custom'||S.draft)?' on':'')+'" data-act="a-custom" data-role="'+r.k+'" data-ch="'+ch+'">Custom</button></div>'+
    (S.draft?aCustom():'')+'</div>'}
  return'<div class="a-row"><div class="a-line"><span class="n">'+r.n+'</span><span>'+btns+'</span></div>'+pk+'</div>'}).join('');
 var prev=LIVE.map(function(r){var f=hl(r),b=bd(r);
  return'<div style="'+(f?'background:'+rgba(f.hex,f.a)+';':'')+'border-color:'+(b||'transparent')+'">'+r.n+'</div>'}).join('');
 return note('<b>Option A · As built</b> (work/roles-a5-colours, 1c31cc8c3). Each row has two text buttons; clicking one opens a text-chip list; Custom opens two hex fields with an Apply button. The preview shows only role names. This is the page as it ships, with no swatches.')+
 chrome('<section style="display:flex;flex-direction:column;gap:8px">'+
  '<div class="sec-head"><span class="flabel" style="font-size:13px">Role colours</span><button class="btn ghost" data-act="reset">Reset to defaults</button></div>'+
  '<div class="card a-rows">'+rows+'<div class="a-row" style="opacity:.45"><div class="a-line"><span class="n">Space Manager · Mast Manager</span><span class="tag">Coming later</span></div></div></div>'+
  '<div class="flabel" style="margin-top:6px">Preview</div><div class="a-prev">'+prev+'</div>'+warnBlock()+'</section>')}
function aCustom(){var d=S.draft;
 function f(key,lab,id){var bad=d.bad&&!okHex(d[key]);return'<label class="flabel" style="flex:1;min-width:110px">'+lab+'<input data-fid="'+id+'" data-act="a-hex" data-key="'+key+'" value="'+esc(d[key])+'" placeholder="#RRGGBB" style="width:100%;font:14px var(--font-mono);padding:6px 8px;border-radius:6px;border:1px solid '+(bad?'var(--danger)':'var(--border-strong)')+';background:var(--bg);color:var(--text);margin-top:2px"></label>'}
 return'<div style="display:flex;flex-direction:column;gap:6px"><div style="display:flex;gap:8px;flex-wrap:wrap">'+f('l',d.same?'Light and dark hex':'Light hex','al')+(d.same?'':f('d','Dark hex','ad'))+'</div>'+
 '<div style="display:flex;justify-content:space-between;align-items:center"><span class="tog'+(d.same?' on':'')+'" data-act="a-same" tabindex="0"><i></i>Same for both</span><button class="btn" data-act="a-apply">Apply</button></div>'+
 (d.bad?'<div class="err">Enter a hex colour such as #5b43e8.</div>':'')+'</div>'}

// ---- Option B: swatch cards ----
function renderB(){
 var cards=ROLES.map(function(r){
  if(r.later)return'<div class="card b-card coming"><div class="b-head"><div class="ic">'+r.ic+'</div><div class="grow"><div class="nm">'+r.n+'</div><div class="ds">'+r.d+'</div></div><span class="tag">Coming later</span></div></div>';
  var w=warnFor(r.k);
  return'<div class="card b-card"><div class="b-head"><div class="ic" style="'+(hl(r)?'background:'+rgba(hl(r).hex,Math.max(hl(r).a,.14))+';':'')+(bd(r)?'box-shadow:inset 0 0 0 1.5px '+bd(r):'')+'">'+r.ic+'</div><div class="grow"><div class="nm">'+r.n+'</div><div class="ds">'+r.d+'</div></div>'+
  (w.length?'<span class="tag" style="color:var(--warning);border-color:var(--warning)" title="'+esc(w.join('; '))+'">▲ '+w.length+' warning'+(w.length>1?'s':'')+'</span>':'')+'</div>'+
  '<div class="b-chan"><div class="lab">Highlight<span class="cur">'+chanLabel(r,'h')+'</span></div><div><div class="b-swatches">'+swatchSet(r.k,'h')+'</div>'+customEd(r.k,'h')+'</div></div>'+
  '<div class="b-chan"><div class="lab">Border<span class="cur">'+chanLabel(r,'b')+'</span></div><div><div class="b-swatches">'+swatchSet(r.k,'b')+'</div>'+customEd(r.k,'b')+'</div></div></div>'}).join('');
 return note('<b>Option B · Swatch cards.</b> One card per role with big round swatches (the real accent colours for the current appearance). The hatched swatch is Theme default, ⊘ is Off, the rainbow opens Custom. A sticky preview stays at the foot of the page so you see each pick repaint immediately.')+
 chrome('<section style="display:flex;flex-direction:column;gap:14px"><div class="sec-head"><div><h2>Role colours</h2><p class="sub">Pick a highlight (row wash) and a border for each role. Text keeps its theme colour.</p></div><button class="btn" data-act="reset">Reset to defaults</button></div>'+
  cards+warnBlock()+'<div class="pvwrap">'+previewPanel('big')+'</div></section>')}

// ---- Option C: role list + detail ----
function renderC(){
 var sel=role(S.sel);
 var list=ROLES.map(function(r){
  if(r.later)return'<button class="rl" disabled><span class="dots"><i class="none"></i></span><span class="nm">'+r.n+'</span><span class="tag">Later</span></button>';
  var f=hl(r),b=bd(r),w=warnFor(r.k).length;
  return'<button class="rl'+(r.k===S.sel?' on':'')+'" data-act="sel" data-role="'+r.k+'"><span class="dots"><i style="--c:'+(f?f.hex:'transparent')+'"'+(f?'':' class="none"')+'></i><i style="--c:'+(b||'transparent')+'" class="'+(b?'':'none')+'"></i></span><span class="nm">'+r.n+'</span>'+(w?'<span class="wa">▲</span>':'')+'</button>'}).join('');
 function chan(ch,title,desc){var v=S.roles[sel.k][ch];
  var cur=ch==='h'?hl(sel):null,bb=ch==='b'?bd(sel):null;
  var pair=v.t==='preset'?(function(){var p=preset(v.p);return'<span class="pair"><i style="background:'+p[1]+'"></i>light '+p[1]+' <i style="background:'+p[2]+'"></i>dark '+p[2]+'</span>'})():'';
  return'<div class="c-ch"><div class="hd"><b>'+title+'</b><span>'+desc+'</span></div><div class="swgrid">'+swatchSet(sel.k,ch,true)+'</div>'+pair+customEd(sel.k,ch)+'</div>'}
 var w=warnFor(sel.k);
 return note('<b>Option C · Role list + detail.</b> Pick a role on the left (two dots show its highlight and border at a glance), then choose colours with large labelled swatches on the right. The preview sits at the top at full size with the selected role outlined, and you can click a preview row to select its role.')+
 chrome('<section style="display:flex;flex-direction:column;gap:14px"><div class="sec-head"><div><h2>Role colours</h2><p class="sub">Preview first, then tune each role.</p></div><button class="btn" data-act="reset">Reset to defaults</button></div>'+
  previewPanel('big',sel.k)+
  '<div class="c-split"><div class="card c-list">'+list+'</div><div class="card c-detail"><div><h3>'+sel.ic+' '+sel.n+'</h3><div class="sub">'+sel.d+'</div></div>'+
  chan('h','Highlight','Washes the whole row at '+Math.round(wash()*100)+'% in '+app()+'.')+chan('b','Border','A solid 1.5px outline. Choose Off for none.')+
  (w.length?'<div class="warns">'+w.map(function(x){return'<div class="warn"><span>This role: <b>'+esc(x)+'</b>. Not blocking.</span></div>'}).join('')+'</div>':'')+
  '<div class="c-foot"><span class="ok">'+(isDef(sel.k)?'Using theme defaults':'Customised')+'</span><button class="btn ghost" data-act="reset-one" data-role="'+sel.k+'">Reset this role</button></div></div></div>'+
  (warnings().length?warnBlock():'')+'</section>')}

// ---- rendering + events ----
function render(){
 var a=document.activeElement,fid=a&&a.getAttribute&&a.getAttribute('data-fid'),pos=a&&a.selectionStart,sy=window.scrollY;
 document.getElementById('optA').innerHTML=renderA();
 document.getElementById('optB').innerHTML=renderB();
 document.getElementById('optC').innerHTML=renderC();
 // re-attach: the shell hides inactive options via the hidden attribute, which survives innerHTML of children
 if(fid){var n=document.querySelector('[data-fid="'+fid+'"]');if(n){n.focus();try{n.setSelectionRange(pos,pos)}catch(e){}}}
 window.scrollTo(0,sy)}

function setVal(k,ch,val){
 var s=S.roles[k];
 if(val==='default'||val==='off')s[ch]={t:val};
 else if(val==='custom'){var p=s[ch].t==='preset'?preset(s[ch].p):preset('Mast');s[ch]={t:'custom',l:p[1],d:p[2],same:false}}
 else s[ch]={t:'preset',p:val.split(':')[1]}}

document.addEventListener('click',function(e){
 var t=e.target.closest('[data-act]');if(!t)return;var act=t.getAttribute('data-act'),k=t.getAttribute('data-role'),ch=t.getAttribute('data-ch');
 if(act==='hex'||act==='a-hex')return;
 if(act==='set'){setVal(k,ch,t.getAttribute('data-val'));if(t.getAttribute('data-close')){S.open=null;S.draft=null}}
 else if(act==='same'){var v=S.roles[k][ch];v.same=!v.same;if(v.same)v.d=v.l}
 else if(act==='sel'){S.sel=k}
 else if(act==='reset'){ROLES.forEach(function(r){S.roles[r.k]={h:{t:'default'},b:{t:'default'}}});S.open=null;S.draft=null}
 else if(act==='reset-one'){S.roles[k]={h:{t:'default'},b:{t:'default'}}}
 else if(act==='open'){S.draft=null;S.open=(S.open&&S.open.k===k&&S.open.ch===ch)?null:{k:k,ch:ch}}
 else if(act==='a-custom'){var c=S.roles[k][ch];S.draft=c.t==='custom'?{l:c.l,d:c.d,same:c.same}:{l:preset('Mast')[1],d:preset('Mast')[2],same:false}}
 else if(act==='a-same'){S.draft.same=!S.draft.same}
 else if(act==='a-apply'){var d=S.draft;if(!okHex(d.l)||(!d.same&&!okHex(d.d))){d.bad=true}else{S.roles[S.open.k][S.open.ch]={t:'custom',l:norm(d.l),d:d.same?norm(d.l):norm(d.d),same:d.same};S.open=null;S.draft=null}}
 render()});
document.addEventListener('input',function(e){
 var t=e.target,act=t.getAttribute&&t.getAttribute('data-act');
 if(act==='hex'){var v=S.roles[t.getAttribute('data-role')][t.getAttribute('data-ch')],key=t.getAttribute('data-key');v[key]=t.value;if(v.same)v.d=t.value;render()}
 else if(act==='a-hex'){S.draft[t.getAttribute('data-key')]=t.value;S.draft.bad=false}});
document.addEventListener('keydown',function(e){var t=e.target;if((e.key==='Enter'||e.key===' ')&&t.getAttribute&&/^(same|a-same)$/.test(t.getAttribute('data-act')||'')){e.preventDefault();t.click()}});
document.addEventListener('mast-mockup-change',render);
render();
})();
