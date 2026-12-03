# Roles

## Project coordination

Open a work item's Details and expand **Project** to configure **Coordination**. **Off** is the default when you mark an item as a project. Choose **Manager** to add its launch row, then select the row and send the first message. A new Manager selection saves delegation as enabled.

For older projects with no saved mode, Mast treats a recorded Manager history as Manager with delegation disabled. The setting is synced with the project. Project blueprints carry the stored setting to new projects. Role chats and history belong to the original project.

Turning a project back into an ordinary item clears its Coordination setting, so marking it as a project again starts from its history: Manager if it has had a Manager, otherwise Off. If the item still has a running Manager or Coordinator when you mark it, Mast keeps that chat only when the mode you choose matches it; otherwise it tells you which mode to choose or to end the chat first.

Set coordination on the device hosting the Space. While a Manager holds the role, starts, or hands off, Mast keeps the project in Manager mode.

An authorized admin chat or the Personal Assistant can use `setProjectCoordination` with a project ID, a stable operation ID, and a mode such as `{"kind":"manager","delegate":true}` or `{"kind":"off"}`. The tool opens a Required Action unless it can verify the exact request in that chat. To authorize the change in chat, type `Set project coordination for PROJECT_ID to Manager with delegation.` and cite that message when calling the operation. After approving a Required Action, the chat retries the same operation.

## Space Manager

Each Space can have one Space Manager, which you turn on and off. A chat holding the role has the same Space-wide powers as an admin chat for that Space only. It can organise the whole outline, archive any chat in the Space, read and message every chat there, start workers in any item outside a coordinated project, and set a project's coordination. An outline change to more than 10 items waits for your **Approve bulk change** unless you turn on **Skip bulk confirmation**. A chat that also has your admin grant uses the grant's settings.

The Space Manager never edits files or lands work. Its own runs and every worker it starts are read-only. It can still message chats that can write, because coordinating them is its job; read-only limits only its own runs and its workers.

Turning the role off takes its rights away at the chat's next call, drops its pending wakes, and tells the chat once. Workers it started keep running. Turning the role on again starts with no chat and continues the same chain. A chat that ever held the role stays read-only. A Space hosted on an older device cannot start a Space Manager. A Space Manager needs a harness with a read-only mode, so Antigravity cannot hold the role.

## Colours

In **Settings → Appearance → Role colours**, choose a highlight (a slim accent strip along the row edge) and border for pinned chats, Project Managers, Leads, and Coordinators. Use the theme defaults, choose a preset, or enter custom hex colours. Custom colours can have separate light and dark values. Turn on **Same for both** to share one value.

Choose **Off** to remove a border. A pinned role keeps its role highlight and uses the pinned border when enabled. The preview updates in the current appearance and flags similar highlights and low-contrast borders. **Reset to defaults** clears all role colour overrides.
