/* Sticky top bar: Light/Dark toggle and an Option switcher.
   Mark each option's markup with data-option="A" (optional data-option-label="Short name").
   The page title comes from document.title. Theme and option live in the URL hash (#dark,B) so links are shareable
   and work from file://. Dispatches a "mast-mockup-change" event on document. */
(function(){
  var css='.ms-bar{position:sticky;top:0;z-index:9999;display:flex;align-items:center;gap:16px;flex-wrap:wrap;padding:10px 20px;background:var(--shell);border-bottom:1px solid var(--border-strong);font:600 14px/1.2 var(--font-sans);color:var(--text)}'+
  '.ms-bar .ms-t{font-size:16px;margin-right:auto}.ms-bar a{color:var(--muted);text-decoration:none;font-weight:500}.ms-bar a:hover{color:var(--text)}'+
  '.ms-seg{display:inline-flex;background:var(--bg);border:1px solid var(--border);border-radius:10px;padding:3px;gap:3px}'+
  '.ms-seg button{border:0;background:transparent;padding:7px 14px;border-radius:7px;cursor:pointer;color:var(--muted);font-weight:600}'+
  '.ms-seg button[aria-pressed=true]{background:var(--accent);color:var(--on-accent)}'+
  '.ms-lab{color:var(--muted);font-weight:500;font-size:13px;margin-right:2px}';
  var st=document.createElement('style');st.textContent=css;document.head.appendChild(st);
  var opts=[].slice.call(document.querySelectorAll('[data-option]'));
  var ids=[];opts.forEach(function(e){var o=e.getAttribute('data-option');if(ids.indexOf(o)<0)ids.push(o)});
  var label={};opts.forEach(function(e){var l=e.getAttribute('data-option-label');if(l)label[e.getAttribute('data-option')]=l});
  var state={theme:'light',opt:ids[0]||null};
  var h=(location.hash||'').replace('#','').split(',');
  h.forEach(function(p){if(p==='dark'||p==='light')state.theme=p;else if(ids.indexOf(p)>=0)state.opt=p});
  if(!location.hash&&window.matchMedia&&matchMedia('(prefers-color-scheme: dark)').matches)state.theme='dark';
  var bar=document.createElement('div');bar.className='ms-bar';
  var home=document.createElement('a');home.textContent='← All pages';home.href=(document.documentElement.getAttribute('data-home')||'../index.html');
  var title=document.createElement('span');title.className='ms-t';title.textContent=document.title;
  bar.appendChild(home);bar.appendChild(title);
  function seg(lab,items,get,set){
    var w=document.createElement('span');var l=document.createElement('span');l.className='ms-lab';l.textContent=lab;w.appendChild(l);
    var s=document.createElement('span');s.className='ms-seg';
    items.forEach(function(it){var b=document.createElement('button');b.textContent=it.text;b.setAttribute('data-v',it.v);
      b.addEventListener('click',function(){set(it.v)});s.appendChild(b)});
    w.appendChild(s);bar.appendChild(w);return s;
  }
  var optSeg=ids.length>1?seg('Option',ids.map(function(i){return{v:i,text:label[i]?i+' · '+label[i]:i}}),null,function(v){state.opt=v;apply()}):null;
  var themeSeg=seg('Theme',[{v:'light',text:'Light'},{v:'dark',text:'Dark'}],null,function(v){state.theme=v;apply()});
  document.body.insertBefore(bar,document.body.firstChild);
  function apply(){
    document.documentElement.setAttribute('data-theme',state.theme);
    opts.forEach(function(e){e.hidden=state.opt!==null&&e.getAttribute('data-option')!==state.opt});
    [optSeg,themeSeg].forEach(function(s,i){if(!s)return;var cur=s===optSeg?state.opt:state.theme;
      [].forEach.call(s.children,function(b){b.setAttribute('aria-pressed',b.getAttribute('data-v')===cur)})});
    var hash=state.theme+(state.opt?','+state.opt:'');
    try{history.replaceState(null,'','#'+hash)}catch(e){}
    document.dispatchEvent(new CustomEvent('mast-mockup-change',{detail:{theme:state.theme,option:state.opt}}));
  }
  apply();
  window.addEventListener('keydown',function(e){if(e.target.tagName==='INPUT')return;
    if(e.key==='d'){state.theme=state.theme==='dark'?'light':'dark';apply()}
    var n=parseInt(e.key,10);if(n>=1&&n<=ids.length){state.opt=ids[n-1];apply()}});
})();
