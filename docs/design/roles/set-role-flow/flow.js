(function(){
'use strict';
const $=(s,r=document)=>r.querySelector(s), $$=(s,r=document)=>[...r.querySelectorAll(s)];
const I={
 folder:'<path d="M2 4.5A1.5 1.5 0 0 1 3.5 3h3l1.5 1.5h4.5A1.5 1.5 0 0 1 14 6v6a1.5 1.5 0 0 1-1.5 1.5h-9A1.5 1.5 0 0 1 2 12z"/>',
 item:'<rect x="2.5" y="2.5" width="11" height="11" rx="2.5"/><path d="M5.5 6.5h5M5.5 9.5h3"/>',
 chat:'<path d="M3 3.5h10a1 1 0 0 1 1 1v6a1 1 0 0 1-1 1H8l-3 2.5v-2.5H3a1 1 0 0 1-1-1v-6a1 1 0 0 1 1-1z"/>',
 pin:'<path d="M9.5 2l4.5 4.5-2 .5-2.5 2.5.3 3-1 1L6 9l-3.5 4.5L2 14l.5-.5L7 10 3.5 7.5l1-1 3 .3L10 4.3z"/>',
 plus:'<path d="M8 3v10M3 8h10"/>',edit:'<path d="M3 13l.5-3L11 2.5 13.5 5 6 12.5z"/>',
 check:'<path d="M3 8.5l3.2 3L13 4.5"/>',archive:'<rect x="2" y="3" width="12" height="3" rx="1"/><path d="M3 6v6.5h10V6M6.5 9h3"/>',
 open:'<path d="M6 3H3v10h10v-3M9 3h4v4M13 3L7 9"/>',
 mgr:'<circle cx="8" cy="5" r="2.5"/><path d="M3 13.5c.5-3 2.5-4.5 5-4.5s4.5 1.5 5 4.5"/>',
 crd:'<path d="M3 4h4v4H3zM9 8h4v4H9zM7 6h2v4"/>',
 x:'<path d="M4 4l8 8M12 4l-8 8"/>',chev:'<path d="M6 4l4 4-4 4"/>',lock:'<rect x="3.5" y="7" width="9" height="6.5" rx="1.5"/><path d="M5.5 7V5a2.5 2.5 0 0 1 5 0v2"/>',
 info:'<circle cx="8" cy="8" r="6"/><path d="M8 7.5v3.5M8 5v.1"/>'};
const ic=(n,c='')=>`<svg class="ic ${c}" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.4" stroke-linecap="round" stroke-linejoin="round">${I[n]}</svg>`;

const ROLE={
 lead:{name:'Manager',cls:'mgr',L:'M',model:'claude-opus-5-5 · high',icon:'mgr',
  blurb:'Plans and delegates the item. Starts Workers, may start up to 2 sub-roles, and reports up to its parent.',
  can:['Starts and steers up to 6 Workers','May start up to 2 sub-Managers/Coordinators','Digests and status flow up to the parent'],no:['Does not land code itself – Workers or a Coordinator do'],
  extra:0},
 coordinator:{name:'Coordinator',cls:'crd',L:'C',model:'claude-sonnet-5-5 · high',icon:'crd',
  blurb:'Delivers a bounded piece of work end-to-end: Workers, integration on its own branch, gating and landing.',
  can:['Starts up to 6 Workers, reviewers and builds','Writes, merges worker branches and lands','Works the item’s pinned plan; reports when done'],no:['Cannot have sub-roles'],
  extra:1.2}};
const ITEM={title:'Quota enforcement rework',proj:'swarm',
 desc:'Replace the soft quota warnings with enforced caps: reservation holds, week-only plans and an ignore-quota override, with tests for each path.',
 kids:['Hard-cap reservation holds','Week-only plan readings','Ignore-quota-limits override','Reservation test matrix','Docs: quota settings']};
const CHATS=[
 {t:'Investigation: reserve holds',m:'claude-opus-5-5',age:'2 h ago',s:'idle'},
 {t:'Quota design notes',m:'claude-sonnet-5-5',age:'yesterday',s:'idle',pin:1},
 {t:'Retro: week-only readings',m:'gpt-6.1-terra',age:'3 d ago',s:'idle'}];
const PARENT='Manager · swarm';
const REASON={
 full:{h:'This project already has 4 roles',d:'swarm is at its limit: Manager · Role policy, Coordinator · Docs v0.3.1, Coordinator · Billing sync and Manager · Outline UI. End or finish one to free a slot.'},
 depth:{h:'Depth limit reached',d:'This item sits under Manager · Role policy › Coordinator · Hold rules. Roles go three deep (Manager → item role → sub-role → Worker), so it cannot have another role.'}};
function tokens(role){
 const parts=[['Title',0.1,'s1'],['Description',1.4,'s2'],['Effective instructions',1.9,'s3'],['Children (5)',1.6,'s4']];
 if(ROLE[role].extra)parts.push(['Pinned plan',ROLE[role].extra,'s5']);
 const tot=parts.reduce((a,p)=>a+p[1],0);return{parts,tot};}
function meter(role,big){
 const{parts,tot}=tokens(role);
 return `<div class="meter">${parts.map(p=>`<i class="${p[2]}" style="width:${p[1]/8*100}%" title="${p[0]}"></i>`).join('')}</div>
 <div class="legend">${parts.map(p=>`<span><i class="${p[2]}"></i>${p[0]} ${p[1].toFixed(1)}k</span>`).join('')}</div>`;}
const tk=r=>tokens(r).tot.toFixed(1);

/* ---------- outline / chat / details ---------- */
function sidebar(st,opt){
 const done=st.view==='success', R=ROLE[st.role], hl=(st.view==='menu'||(opt==='C'&&st.view!=='success'&&st.view!=='menu')||(opt==='B'&&st.view!=='success'))?'hl':'';
 const adopt=done&&st.mode==='adopt';
 let h=`<div class="sp"><span class="logo">M</span>Mast <span class="meta" style="font-weight:400;margin-left:auto">Space</span></div>
 <div class="row proj">${ic('chev')}${ic('folder')}<span class="t">swarm</span><span class="badge plain">2 of 4 roles</span></div>
 <div class="row role ind1"><span class="dot run"></span><span class="t">Manager</span><span class="badge mgr">project</span></div>
 <div class="row role ind1"><span class="dot run"></span><span class="t">Role policy &amp; admission</span><span class="badge mgr">Manager</span></div>
 <div class="row ind2"><span class="dot"></span>${ic('chat')}<span class="t">Policy tests</span></div>`;
 if(done){
  h+=`<div class="row role fresh ${R.cls} ind1 sel" data-target><span class="dot run"></span><span class="t">${ITEM.title}</span><span class="badge ${R.cls}">${R.name}</span></div>
  <div class="row ind2"><span class="meta" style="font-size:11.5px">${R.model.split(' ')[0]} · starting…</span></div>
  <div class="row ind2"><span class="badge pin">${ic('pin')}</span>${ic('chat')}<span class="t">Quota design notes</span></div>
  ${adopt?'':'<div class="row ind2"><span class="dot"></span>'+ic('chat')+'<span class="t">Investigation: reserve holds</span></div>'}`;
 } else {
  h+=`<div class="row ind1 ${hl} ${st.view==='menu'?'':''}" data-target>${ic('chev')}${ic('item')}<span class="t">${ITEM.title}</span><span class="meta">5</span></div>
  <div class="row ind2"><span class="badge pin">${ic('pin')}</span>${ic('chat')}<span class="t">Quota design notes</span></div>
  <div class="row ind2"><span class="dot"></span>${ic('chat')}<span class="t">Investigation: reserve holds</span></div>
  <div class="row ind2">${ic('item')}<span class="t">Hard-cap reservation holds</span></div>
  <div class="row ind2">${ic('item')}<span class="t">Week-only plan readings</span></div>`;
 }
 h+=`<div class="row role crd ind1"><span class="dot wait"></span><span class="t">Docs for v0.3.1</span><span class="badge crd">Coordinator</span></div>
 <div class="row ind1">${ic('chev')}${ic('item')}<span class="t">Outline UI polish</span></div>
 <div class="sep"></div>
 <div class="row proj">${ic('chev')}${ic('folder')}<span class="t">website</span></div>`;
 return h;}

function mainArea(st){
 if(st.view==='success'){const R=ROLE[st.role];
  return `<div class="mh"><span class="glyph ${R.cls}">${R.L}</span><div><h3>${R.name} · ${ITEM.title}</h3><div class="meta">${st.mode==='adopt'?'Adopted “Investigation: reserve holds” · '+'claude-opus-5-5':R.model} · reports to ${PARENT}</div></div><span class="badge ok" style="margin-left:auto">● starting</span></div>
  <div class="chat">
   <div class="msg"><small>Context packet · ${tk(st.role)}k of 8k</small><b>${ITEM.title}</b><br>${ITEM.desc}<ul>${ITEM.kids.slice(0,4).map(k=>`<li>${k}</li>`).join('')}<li>…and 1 more child</li></ul></div>
   <div class="msg"><small>${R.name}</small>${st.mode==='adopt'?'Adopted this chat. I have the packet and my history — picking up from the reserve-hold investigation.':'Read the packet. I will '+(st.role==='lead'?'split this into Workers per child item and report progress to the swarm Manager.':'take the pinned plan, one Worker per task, integrate on <code>work/quota-rework</code> and land.')}</div>
  </div><div class="composer">Message ${R.name}…</div>`;}
 return `<div class="mh"><span class="glyph mgr">M</span><div><h3>Manager · swarm</h3><div class="meta">claude-opus-5-5 · 4 Workers running</div></div></div>
 <div class="chat">
  <div class="msg me"><small>You</small>What is left before the v0.3.1 gate?</div>
  <div class="msg"><small>Manager</small>Three items still open. <b>Quota enforcement rework</b> is the largest: five child items, no owner yet.<ul><li>Role policy &amp; admission — Manager running</li><li>Docs for v0.3.1 — Coordinator waiting on review</li><li>Quota enforcement rework — unassigned</li></ul></div>
  <div class="msg"><small>Manager</small>I suggest giving the quota item its own Manager so I can stay at project level.</div>
 </div><div class="composer">Message Manager…</div>`;}

function details(st,opt){
 const done=st.view==='success',R=ROLE[st.role];
 const btnOff=st.view==='disabled'&&opt!=='B'; const reason=REASON[st.reason];
 let roles;
 if(done)roles=`<div class="card" style="padding:12px;display:flex;gap:10px;align-items:center;border-color:var(--f-${R.cls}-line)"><span class="glyph ${R.cls}">${R.L}</span><div style="flex:1"><b>${R.name}</b><div class="hint">${R.model.split(' ')[0]} · starting</div></div><span class="badge ok">new</span></div>
  <p style="margin-top:8px">Reports to <b>${PARENT}</b>. 3 of 4 roles used in swarm.</p>`;
 else roles=`<p style="margin-bottom:10px">No role on this item. Parent would be <b>${PARENT}</b>.</p>
  <div style="display:flex;gap:8px;flex-wrap:wrap">
   <button class="btn sm" data-go="open:lead" ${btnOff?'disabled':''}>${ic('mgr')} Set Manager…</button>
   <button class="btn sm" data-go="open:coordinator" ${btnOff?'disabled':''}>${ic('crd')} Set Coordinator…</button></div>
  ${btnOff?`<p style="margin-top:8px;color:var(--f-err);font-size:12.5px">${ic('lock')} ${reason.h}</p>`:''}`;
 return `<div class="tabs"><span>Chat info</span><span class="on">Details</span><span>Files</span></div>
 <div class="dt"><h4>${ITEM.title}</h4><div><span class="badge plain">In progress</span> <span class="badge plain">5 children</span></div>
 <div class="k">Description</div><p>${ITEM.desc}</p>
 <div class="k">Roles</div>${roles}
 <div class="k">Children</div>${ITEM.kids.slice(0,3).map(k=>`<span class="chip">${k}</span>`).join('')}<span class="chip">+2</span></div>`;}

/* ---------- shared form pieces ---------- */
function chainHtml(st){const R=ROLE[st.role];
 return `<div class="chain"><span class="node">${ic('mgr')} ${PARENT}</span><span class="arrow">→</span><span class="node new ${R.cls}"><span class="badge ${R.cls}">${R.name}</span> this item</span><span class="arrow">→</span><span class="node">≤ 6 Workers</span></div>`;}
function adoptList(st){return `<div class="adopt">${CHATS.map((c,i)=>`<div class="ar ${st.chat===i?'on':''}" data-chat="${i}"><span class="rad"></span>${c.pin?'<span class="badge pin">'+ic('pin')+'</span>':ic('chat')}<span style="flex:1;min-width:0;overflow:hidden;text-overflow:ellipsis">${c.t}</span><span class="meta">${c.m} · ${c.age}</span></div>`).join('')}</div>
 <p class="hint" style="margin:7px 0 0;font-size:12.5px">Keeps history and model; gets the packet as its next message. Chats that already hold a role are hidden.</p>`;}
function modelKv(st){const R=ROLE[st.role],c=CHATS[st.chat];
 const rm=st.mode==='adopt'?`${c.m} <span class="badge plain">kept from chat</span>`:R.model+' <span class="badge plain">from Space settings</span>';
 return `<div class="kv"><span class="k">${R.name} model</span><span>${rm}</span><span class="k">Worker model</span><span>claude-sonnet-5-5 · medium <span class="badge plain">from Space settings</span></span></div>`;}
function modeToggle(st){return `<div class="toggle2"><button data-mode="new" class="${st.mode==='new'?'on':''}">Start a new chat</button><button data-mode="adopt" class="${st.mode==='adopt'?'on':''}">Use existing chat…</button></div>`;}
const startLabel=st=>st.mode==='adopt'?`Adopt as ${ROLE[st.role].name}`:`Start ${ROLE[st.role].name}`;
const startBtn=st=>`<button class="btn pri ${ROLE[st.role].cls}" data-go="start">${startLabel(st)}</button>`;
function banner(st){const r=REASON[st.reason];return `<div class="banner err">${ic('lock')}<div><b>${r.h}</b><span>${r.d}</span></div></div>`;}

/* ---------- Option A: modal dialog ---------- */
function dlgA(st){const R=ROLE[st.role];
 const card=r=>{const x=ROLE[r];return `<button class="rc ${x.cls} ${st.role===r?'on':''}" data-role="${r}"><div class="h"><span class="glyph ${x.cls}">${x.L}</span>${x.name}<span class="rad"></span></div><p>${x.blurb}</p><ul>${x.can.map(c=>`<li>${c}</li>`).join('')}</ul></button>`;};
 return `<div class="scrim"><div class="dlg ${st.mode==='adopt'?'adoptmode':''}">
 <div class="hd"><span class="glyph ${R.cls}" style="width:38px;height:38px;font-size:18px">${R.L}</span><div><h3>Set ${R.name} for “${ITEM.title}”</h3><div class="sub">Work item · ${ITEM.proj} · 5 children · creates a role row in the outline</div></div><button class="btn sm" style="margin-left:auto" data-go="close">${ic('x')}</button></div>
 <div class="cols"><div class="l">
  <div><div class="lbl">Role</div><div class="rcards">${card('lead')}${card('coordinator')}</div></div>
  <div><div class="lbl">Chat</div>${modeToggle(st)}${st.mode==='adopt'?'<div style="margin-top:10px">'+adoptList(st)+'</div>':''}</div>
  <div><div class="lbl">Reports to</div>${chainHtml(st)}</div>
  ${st.mode==='adopt'?'':'<div><div class="lbl">Models</div>'+modelKv(st)+'</div>'}
  ${st.mode==='adopt'?'<div>'+modelKv(st)+'</div>':''}
 </div><div class="r">
  <div class="lbl" style="margin:0">Item context packet</div>
  <div style="display:flex;align-items:baseline;gap:8px"><span style="font-size:26px;font-weight:700">${tk(st.role)}k</span><span class="hint">of 8k tokens · ${Math.round(tokens(st.role).tot/8*100)}%</span><span class="badge ok" style="margin-left:auto">fits</span></div>
  ${meter(st.role)}
  <div class="pk"><b>${ITEM.title}</b><div style="margin:4px 0 8px">${ITEM.desc.slice(0,96)}…</div>
   ${ITEM.kids.map(k=>`<div class="ln"><span>${ic('item')}</span><span style="color:var(--f-text)">${k}</span></div>`).join('')}
   <div class="ln" style="margin-top:4px"><span style="color:var(--f-faint)">+ effective instructions (inherited from swarm)</span></div></div>
  <p class="hint" style="margin:0">Sent as the first message. Anything over 8k is trimmed from the children list first.</p>
 </div></div>
 <div class="ft"><span class="sp2">${ic('info')} Uses 1 of the 2 free role slots in swarm (3 of 4 after).</span><button class="btn" data-go="close">Cancel</button>${startBtn(st)}</div>
 </div></div>`;}

/* ---------- Option B: right sidebar panel ---------- */
function panelB(st){const R=ROLE[st.role],dis=st.view==='disabled';
 const opt=r=>{const x=ROLE[r];return `<button class="rowopt ${x.cls} ${st.role===r?'on':''}" data-role="${r}" ${dis?'disabled':''}><span class="glyph ${x.cls}">${x.L}</span><div><b>${x.name}</b><span>${r==='lead'?'Plans and delegates; can start sub-roles.':'Delivers end to end and lands the work.'}</span></div></button>`;};
 return `<div class="tabs"><span>Chat info</span><span class="on">Details</span><span>Files</span></div>
 <div class="panel">
  <div class="ph"><span class="glyph ${R.cls}">${R.L}</span><div><h4>Set a role</h4><div class="hint">${ITEM.title}</div></div><button class="btn sm" style="margin-left:auto" data-go="close">${ic('x')}</button></div>
  ${dis?banner(st):''}
  <div style="display:flex;flex-direction:column;gap:8px">${opt('lead')}${opt('coordinator')}</div>
  ${modeToggle(st)}
  ${st.mode==='adopt'?adoptList(st):''}
  <div class="box" style="${dis?'opacity:.55':''}"><div class="lbl" style="margin-bottom:5px">Reports to</div><div class="chain"><span class="node">${ic('mgr')} ${PARENT}</span><span class="arrow">→</span><span class="node new ${R.cls}">${R.name}</span></div>
   <div class="lbl" style="margin:12px 0 5px">Packet · ${tk(st.role)}k of 8k</div>${meter(st.role)}</div>
  <div class="hint" style="${dis?'opacity:.55':''}">${R.name}: ${st.mode==='adopt'?CHATS[st.chat].m+' (kept)':R.model} · Workers: claude-sonnet-5-5 · medium</div>
  <div style="margin-top:auto;display:flex;gap:8px"><button class="btn" data-go="close">Cancel</button><button class="btn pri ${R.cls}" style="flex:1;justify-content:center" ${dis?'disabled':'data-go="start"'}>${startLabel(st)}</button></div>
 </div>`;}

/* ---------- Option C: quick popover ---------- */
function popC(st){const R=ROLE[st.role],dis=st.view==='disabled';
 return `<div class="pop" data-pop>
  <div class="ph"><span class="glyph ${R.cls}">${R.L}</span>Set role · <span style="font-weight:400;color:var(--f-dim)">${ITEM.title}</span><button class="btn sm" style="margin-left:auto;padding:3px 8px" data-go="close">${ic('x')}</button></div>
  ${dis?banner(st):''}
  <div class="pill2"><button class="${ROLE.lead.cls} ${st.role==='lead'?'on':''}" data-role="lead" ${dis?'disabled':''}><span class="glyph mgr" style="width:22px;height:22px;font-size:12px">M</span>Manager</button>
  <button class="crd ${st.role==='coordinator'?'on':''}" data-role="coordinator" ${dis?'disabled':''}><span class="glyph crd" style="width:22px;height:22px;font-size:12px">C</span>Coordinator</button></div>
  <p class="hint" style="margin:0">${R.blurb}</p>
  <div class="kv" style="${dis?'opacity:.5':''}"><span class="k">Reports to</span><span>${PARENT}</span>
   <span class="k">Chat</span><span><div class="toggle2" style="padding:2px"><button data-mode="new" class="${st.mode==='new'?'on':''}">New</button><button data-mode="adopt" class="${st.mode==='adopt'?'on':''}">Existing…</button></div></span>
   ${st.mode==='adopt'?`<span class="k">Adopt</span><span><div class="field" style="padding:6px 10px" data-chat="${(st.chat+1)%3}">${ic('chat')}<span class="sp2">${CHATS[st.chat].t}</span><span class="meta">${CHATS[st.chat].m}</span>${ic('chev')}</div></span>`:''}
   <span class="k">Model</span><span>${st.mode==='adopt'?CHATS[st.chat].m+' (kept)':R.model}</span>
   <span class="k">Workers</span><span>claude-sonnet-5-5 · medium</span>
   <span class="k">Packet</span><span><div style="display:flex;align-items:center;gap:8px"><div style="flex:1">${'<div class="meter">'+tokens(st.role).parts.map(p=>`<i class="${p[2]}" style="width:${p[1]/8*100}%"></i>`).join('')+'</div>'}</div><b>${tk(st.role)}k</b><span class="meta">/ 8k</span></div>
     <a href="#" data-go="noop" style="font-size:12.5px;color:var(--f-accent)">Preview packet ▸</a></span></div>
  <div style="display:flex;align-items:center;gap:10px"><span class="kbd">Esc</span><span class="hint" style="flex:1">to cancel</span>${dis?'<button class="btn" data-go="close">Open roles list</button>':''}<button class="btn pri ${R.cls}" ${dis?'disabled':'data-go="start"'}>${startLabel(st)} <span class="kbd" style="color:inherit;border-color:rgba(255,255,255,.4)">↵</span></button></div>
 </div>`;}

/* ---------- menu ---------- */
function menu(st,off){const mi=(i,t,sc,x)=>`<div class="mi ${x||''}" ${x&&x.includes('off')?'':'data-go="open:'+(t.includes('Coordinator')?'coordinator':'lead')+'"'}>${ic(i)}${t}<span class="sc">${sc||''}</span></div>`;
 const plain=(i,t,sc)=>`<div class="mi">${ic(i)}${t}<span class="sc">${sc||''}</span></div>`;
 const m=st.view==='menu'?'act':'';
 return `<div class="menu" data-menu>${plain('open','Open')}${plain('edit','Rename','F2')}${plain('plus','Add child item')}${plain('chat','New chat here')}<hr>
 <div class="mi ${off?'off':'act'}" ${off?'':'data-go="open:lead"'} data-tipfor>${ic('mgr')}Set Manager…${off?'<span class="sc">'+ic('lock')+'</span>':''}</div>
 <div class="mi ${off?'off':''}" ${off?'':'data-go="open:coordinator"'}>${ic('crd')}Set Coordinator…${off?'<span class="sc">'+ic('lock')+'</span>':''}</div><hr>
 ${plain('check','Mark complete')}${plain('archive','Archive')}</div>`;}
function tipHtml(st){const r=REASON[st.reason];return `<div class="tip" data-tip><b>${r.h}</b>${r.d}</div>`;}

/* ---------- frame ---------- */
function build(st,opt){
 let side=sidebar(st,opt), main=mainArea(st), right, over='';
 const useB=opt==='B'&&(st.view==='dialog'||st.view==='adopt'||st.view==='disabled');
 right=useB?panelB(st):details(st,opt);
 const v=st.view;
 if(v==='menu')over=menu(st,false);
 if(v==='dialog'||v==='adopt'){ if(opt==='A')over=dlgA(st); if(opt==='C')over=popC(st); }
 if(v==='disabled'){ if(opt==='A')over=menu(st,true)+tipHtml(st); if(opt==='C')over=popC(st); }
 if(v==='success')over=`<div class="toast"><span class="tick">✓</span><div><b>${ROLE[st.role].name} started</b><small>${ITEM.title} · reports to ${PARENT}</small></div></div>`;
 return `<div class="win"><div class="tb"><i></i><i></i><i></i><span>Mast — Space · swarm</span></div>
 <div class="body"><aside class="side">${side}</aside><section class="main">${main}</section><aside class="right">${right}</aside></div>${over}</div>`;}
function place(frame){
 const win=$('.win',frame),wr=win.getBoundingClientRect(),t=$('[data-target]',win);if(!t)return;
 const tr=t.getBoundingClientRect(),y=tr.top-wr.top;
 const m=$('[data-menu]',win);if(m){m.style.left='150px';m.style.top=Math.min(y+14,wr.height-m.offsetHeight-14)+'px';
  const tip=$('[data-tip]',win);if(tip){const it=$('[data-tipfor]',win).getBoundingClientRect();tip.style.left=(150+m.offsetWidth+10)+'px';tip.style.top=(it.top-wr.top-8)+'px';}}
 const p=$('[data-pop]',win);if(p){p.style.left='282px';p.style.top=Math.max(48,Math.min(y-18,wr.height-p.offsetHeight-14))+'px';
  $('.pop',win).style.setProperty('--ay',(y-parseFloat(p.style.top)+2)+'px');}
}
const STEPS=[
 {id:'menu',n:1,h:'Context-menu entry',c:'Right-click the item in the outline. Set Manager… and Set Coordinator… sit in their own group between the item actions and Complete/Archive. They are hidden on projects (the project role comes from the project setting).'},
 {id:'dialog',n:2,h:'Choose the role',c:'Role choice with a short explanation, who it reports to, the context packet against the 8k budget, and the models. Click the cards, the chat toggle and Start – the frame runs through to the success state.'},
 {id:'adopt',n:3,h:'Use existing chat (adoption)',c:'Front end for engine item 97eac408’s adopt flow: pick one of the item’s own chats; it keeps its history and model and becomes the role chat.'},
 {id:'disabled',n:4,h:'Refused by policy',c:'Shown with the engine’s refusal text so nothing is a silent grey-out. Use the switch to see both reasons.'},
 {id:'success',n:5,h:'Success: the role row appears',c:'The item row becomes a combined role row with its role colour and a status glyph, the toast confirms, and Details shows the new role. With combine-off it would appear as a separate role row first among the children.'}];
const frames=[];
function mount(opt){
 const host=$('[data-option="'+opt+'"] main');
 STEPS.forEach(s=>{
  const st={view:s.id,role:'lead',mode:s.id==='adopt'?'adopt':'new',chat:0,reason:'full'};
  const sec=document.createElement('section');sec.className='step';
  sec.innerHTML=`<h2><span class="n">${s.n}</span>${s.h}</h2><p class="cap">${s.c}</p>${s.id==='disabled'?`<div class="tools">Reason: <div class="seg"><button data-reason="full" class="on">4 roles</button><button data-reason="depth">Depth limit</button></div></div>`:''}<div class="scroll"><div class="fr"></div></div>`;
  host.appendChild(sec);
  const o={st,fr:$('.fr',sec),orig:s.id,opt};frames.push(o);
  sec.addEventListener('click',e=>onClick(e,o,sec));
 });}
function paint(o){o.fr.innerHTML=build(o.st,o.opt);if(o.fr.offsetParent)place(o.fr);}
function onClick(e,o,sec){const st=o.st;
 const r=e.target.closest('[data-reason]');if(r){st.reason=r.dataset.reason;$$('[data-reason]',sec).forEach(b=>b.classList.toggle('on',b===r));paint(o);return;}
 const a=e.target.closest('[data-role],[data-mode],[data-chat],[data-go]');if(!a)return;e.preventDefault();
 if(a.dataset.role){st.role=a.dataset.role}
 else if(a.dataset.mode){st.mode=a.dataset.mode}
 else if(a.dataset.chat!==undefined){st.chat=+a.dataset.chat}
 else{const g=a.dataset.go;
  if(g.startsWith('open:')){st.role=g.slice(5);st.view=o.orig==='disabled'?'disabled':(st.mode==='adopt'?'adopt':'dialog');if(o.orig==='menu'||o.orig==='success')st.view='dialog';}
  else if(g==='start')st.view='success';
  else if(g==='close')st.view=o.orig==='success'?'menu':(o.orig==='disabled'?'disabled':'menu');
  if(g==='close'&&o.orig==='disabled'){return;}
 }
 paint(o);}
const BLURB={
 A:[['Focused modal','Everything on one screen: two big role cards, chat choice, parent chain and a live packet meter. Best for a deliberate, once-per-item decision.'],['Best for','First-time users and the “explain it to me” moment. Blocks the app while open.'],['Cost','Most UI to build; covers the chat. Disabled state lives in the menu tooltip.']],
 B:[['Sidebar panel','The form lives in Details → Roles, in place, so the outline and the chat stay visible. The context menu just opens Details on this panel.'],['Best for','Looking at the item and its children while deciding; no modal. Narrow, so cards become compact rows.'],['Cost','Cramped for the packet preview; refusal shows as an inline banner.']],
 C:[['Quick popover','Anchored to the row: pick role, hit Return. Packet is a one-line meter with a Preview link. Fastest for repeat use.'],['Best for','Power users starting many roles; keeps context on screen.'],['Cost','Less explanation up front; refusal is a popover explaining why, with a disabled Start.']]};
['A','B','C'].forEach(o=>{$('[data-option="'+o+'"] .blurb').innerHTML=BLURB[o].map(b=>`<div class="c"><b>${b[0]}</b>${b[1]}</div>`).join('');mount(o);});
frames.forEach(paint);
document.addEventListener('mast-mockup-change',e=>frames.forEach(o=>{if(o.opt===e.detail.option)paint(o)}));
})();
