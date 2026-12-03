/* Layout variants for the overhaul mockups.
   (.ng = hidden in guided, shown in minimal and compact)
   Any element with data-layouts is cloned three times, once per UI layout setting (Minimal, Compact, Guided),
   each clone tagged data-layout="minimal|compact|guided" and data-option="Minimal|Compact|Guided" so the
   shared option switcher (mockup-shell.js, keys 1-3, hash #light,Compact) shows one at a time.
   Load after overhaul.js and before mockup-shell.js.
   Conditional classes inside a template:
     .g   guided only          .c   compact only         .m   minimal only
     .mg  hidden in compact    .nm  hidden in minimal    .lbl button label (guided only)
     .st .w  status word (guided only) */
(function(){
  var L=[['Minimal','minimal'],['Compact','compact'],['Guided','guided']];
  [].slice.call(document.querySelectorAll('[data-layouts]')).forEach(function(tpl){
    var parent=tpl.parentNode;
    L.forEach(function(l){
      var c=tpl.cloneNode(true);
      c.removeAttribute('data-layouts');
      c.setAttribute('data-layout',l[1]);
      c.setAttribute('data-option',l[0]);
      parent.insertBefore(c,tpl);
    });
    parent.removeChild(tpl);
  });
})();
