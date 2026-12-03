import json,sys
out=sys.argv[1]
R={
1:("Industrial and Horizon styles removed (UiStyleId, ConversationVariant, theme families, Appearance Style row); old uiStyle and theme ids migrate silently to the Mast default with the matching layout.",["T1"],["cargo nextest run -p mast-ui -p mast-theme (desktop)","ui-preview --light-only --screens appearance --layouts minimal,compact,guided"],"Styles (R1)"),
2:("Layout tokens: rows 30/24/32 px; Compact 12 px type and 232 px rail; the dense toggle is removed.",["T3"],["cargo nextest run -p mast-ui ui_style (desktop)","ui-preview --light-only --screens chat,overview-column"],"Layouts (R2, R6)"),
3:("Panel fills (D-70): sidebar grey only on the Overview rail; in Minimal and Guided the right pane has its own fill (--pane) distinct from the main window and the rail; other panels on the page background behind a border; inset fills use the hover tint.",["T4"],["cargo nextest run -p mast-ui -p mast-theme (desktop)","ui-preview --screens chat,appearance,walkthrough,artifact light and dark"],"Colour rules (R3, R4)"),
4:("Role stripe (D-68, D-72): every chat and work-item row carries a 3 px stripe in its role colour, indented to the row depth (right of the tree guide) (Manager, Space Manager, Coordinator, Lead; accent for workers and plain rows); none on project headers, scheduled tasks or placeholders; role hues elsewhere only on badges and role-chat chips; Queued/Building is a hollow accent ring; Needs-you edges use status colours.",["T4"],["cargo nextest run -p mast-ui colour_rules (desktop)","ui-preview --screens overview-column,needs-you light and dark"],"Colour rules (R3, R4)"),
5:("Appearance has Theme, Accent, Fonts, a Layout chooser, Overview options and Status light; no Style row.",["T3"],["ui-preview --light-only --screens appearance --layouts minimal,compact,guided"],"Settings (R5, R15)"),
6:("Minimal: dots, icon-only controls with tooltips, no hints. Guided: status words, labels, hints and a dismissible help card per page.",["T3"],["ui-preview --light-only all layouts","ui-flow scenario dismissing a help card"],"Layouts (R2, R6)"),
7:("Compact has no right pane (D-70): the pane becomes the main window and the page's own content (chat, task table, diff) docks along the bottom at 188 px; Cmd-J expands the dock, Esc closes the pane.",["T5"],["ui-flow scenario opening and closing a pane in Compact","ui-preview --light-only --screens chat --layouts compact"],"Workspace (R7-R9)"),
8:("Compact status bar shows running, needs you, build, branch and quota.",["T5"],["cargo nextest run -p mast-ui status_bar (desktop)","ui-preview --light-only --layouts compact"],"Workspace (R7-R9)"),
9:("Workspace page (01): rail, chat with folded tool rows, composer and Item pane per the mockup.",["T6"],["ui-preview --light-only --screens chat all layouts"],"Workspace (R7-R9)"),
10:("Overview rail (02): row anatomy per layout, hover actions and view options.",["T6"],["ui-preview --light-only --screens overview-column all layouts"],"Overview (R10, R11)"),
11:("Move under... is one row-menu line opening a pop-up grouped by project, current parent greyed, filter box, keys right/enter open and left/esc close, scrolling and on-screen positioning.",["T2"],["cargo nextest run -p mast-ui move_under (desktop)","ui-flow scenario for the Move under pop-up"],"Overview (R10, R11)"),
12:("Work item page (03): header facts, Work group open, Context and Project closed with summary chips, glance rail.",["T7"],["ui-preview --light-only --screens details all layouts"],"Item page (R12)"),
13:("Needs you (04): cards grouped by consequence, every kind answerable in place, origin chat tail beside. Card height cap: every Needs-you card wherever it appears (page, Item-pane asks, popover, menu bar) is at most 340 px tall (232 px in Compact), title and actions pinned, long commands truncated to 4 lines (3 in Compact) with Show all, opened body scrolls inside the card.",["T7"],["ui-preview --light-only --screens needs-you all layouts with a long-command approval","unit test for the cap per layout","ui-flow scenario answering a card in place and expanding a long command with the actions still visible"],"Needs you (R13)"),
14:("Dialogs (05): Start Chat, New item, Hand off with the directives strip (Accept all on by default).",["T8"],["ui-preview --light-only --screens hand-off-directives all layouts"],"Dialogs (R14)"),
15:("Settings (06): Token usage ledger and Accounts with caps per the mockup.",["T9"],["ui-preview --light-only --screens token-usage,settings-accounts all layouts"],"Settings (R5, R15)"),
16:("Scheduled tasks (07): table with next and last run, definition and run-history pane.",["T9"],["ui-preview --light-only scheduled screen all layouts"],"Scheduled (R16)"),
17:("Review (08): viewed state, diff threads and suggestions, walkthrough, checks, submit.",["T9"],["ui-preview --light-only --screens walkthrough all layouts"],"Review (R17)"),
18:("Artifacts (09): plan with questions in place and contents rail; options side by side.",["T9"],["ui-preview --light-only --screens artifact all layouts"],"Artifacts (R18)"),
19:("Status surfaces (10): command palette, running chats popover with Builds, menu bar item.",["T6"],["ui-preview --light-only --screens builds all layouts"],"Status (R19)"),
20:("Directive changes reach David by six routes (bell FYI count, header/top-bar chip, Compact status bar and menu bar count, hand-off strip, per-project notice, item Directives entry), plus the Hand-off contents card and Open diff table.",["T10"],["ui-preview --light-only --screens needs-you-directives,hand-off-directives all layouts"],"Directives (R20)"),
21:("Swarm: Active Leads table, quota per provider window with burn per Lead and projection, Guided S0-S7 strip.",["T11"],["ui-preview --light-only --screens details-swarm all layouts"],"Swarm (R21, R22)"),
22:("Verification matrix table: filters All/Gaps/Blocked/Docs owed, progress bar, gap row expanding with actions.",["T11"],["ui-preview --light-only --screens details-swarm","ui-flow scenario expanding a gap row"],"Swarm (R21, R22)"),
23:("Living-docs ledger with status, class, owner, linked REQs, filters, and a detail pane (owed updates, drift findings, exempt form, watch paths, history, register form in Guided).",["T12"],["cargo nextest run --workspace (desktop, engine RPC)","ui-preview --light-only living docs screen all layouts"],"Living docs (R23)"),
24:("Guided explainers: explainer blocks beside each feature and the What / How / Use strip on pages 1, 3, 4, 7, 8, 9, 10, Guided only.",["T13"],["ui-preview --light-only every screen Guided vs Minimal"],"Guided help (R24)"),
25:("In-app light and dark screenshots of every page in the three layouts; PR to main approved by David (D-54).",["T14"],["ui-preview full set, light and dark, all layouts"],"Guided help (R24)"),
}
T=[
("T1","Remove the Industrial and Horizon styles (3e17c796)",[],"M",[1]),
("T2","Move under... submenu (a696f7c1)",[],"S",[11]),
("T3","Layout tokens, behaviours and the Appearance Layout chooser (9658c8d7)",[("T1","build")],"M",[2,5,6]),
("T4","Colour rules for the rail grey and role colours (b4f5b14c)",[("T1","build")],"M",[3,4]),
("T5","Compact right-pane icon rail with drawer and status bar (a1dd3558)",[("T3","build")],"M",[7,8]),
("T6","Workspace, Overview rail and status surfaces (c796de53)",[("T3","build"),("T4","build")],"L",[9,10,19]),
("T7","Work item page and Needs you (5da49068)",[("T3","build"),("T4","build")],"L",[12,13]),
("T8","Dialogs: Start Chat, New item, Hand off (9471d3bf)",[("T3","build"),("T4","build")],"M",[14]),
("T9","Settings, Scheduled, Review and Artifacts pages (b5fe05f8)",[("T3","build"),("T4","build")],"L",[15,16,17,18]),
("T10","Directive-change routes, Hand-off contents card, Open diff (876f132b)",[("T3","build"),("T4","build")],"L",[20]),
("T11","Swarm Active Leads, quota and the verification matrix table (d873acfa)",[("T3","build"),("T4","build")],"L",[21,22]),
("T12","Living-docs ledger: engine data (phase A, 3cc3c8f3) then UI",[("T3","merge"),("T4","merge")],"L",[23]),
("T13","Guided explainers in the app (8cdafdf2)",[(f"T{i}","build") for i in range(6,13)],"M",[24]),
("T14","Final in-app screenshots and PR to main",[("T13","build")],"S",[25]),
]
sizes={"S":[50,300],"M":[300,1200],"L":[800,3000]}
tickets=[]
for tid,title,deps,sz,reqs in T:
    build=[d for d in deps if d[1]=="build"]
    tickets.append({"id":tid,"title":title,
      "goal":"Implement "+", ".join(f"REQ-{r}" for r in reqs)+" to the approved mockups in `docs/design/overhaul/`.",
      "behavior":[{"text":R[r][0],"questions":[]} for r in reqs] if False else [{"text":R[r][0],"row":f"R{r}"} for r in reqs],
      "acceptance":[c for r in reqs for c in R[r][2]],
      "outOfScope":[],"contract":None,"where":[],
      "dependsOn":[{"id":d,"mode":m} for d,m in deps],
      "status":{"state":"blocked-by-tickets" if build else "buildable","questions":[]},
      "size":{"label":sz,"lines":sizes[sz]},
      "contextPacket":{"tier":2,"estimatedTokens":6000}})
plan={"kind":"plan","title":"Mast UI overhaul: plan and verification matrix",
 "summary":"Build the approved rev 2 mockups (11 pages x Minimal/Compact/Guided) into Mast on `work/mast-ui-overhaul`. REQ-n here is Rn in `docs/plans/ui-overhaul/PLAN.md`; living doc `docs/design/overhaul/IMPLEMENTATION.md`.",
 "scope":{"constraints":["No Cargo on the laptop; desktop slots under the D-25 gate","Push to origin only; every merge to the feature branch is pushed (D-53)","David approves in-app screenshots before main (D-54)"],"in":["All 11 mockup pages in three layouts","Removal of Industrial and Horizon","Guided explainers"],"out":[],"optional":[]},
 "tickets":tickets,
 "requirements":[{"id":f"REQ-{n}","text":R[n][0],"tickets":R[n][1],"acceptanceCommands":R[n][2],"docRequirements":["docs/design/overhaul/IMPLEMENTATION.md § "+R[n][3]]} for n in range(1,26)],
 "verification":[{"ticket":None,"text":"Each ticket: desktop clippy and nextest for touched crates, light-only previews of its screens in all three layouts, independent review, then merge into work/mast-ui-overhaul and push."}]}
json.dump(plan,open(out,"w"),indent=1,ensure_ascii=False)
print("ok",len(tickets),len(plan["requirements"]))
