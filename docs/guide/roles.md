# Roles

## Project coordination

Open a work item's Details and expand **Project** to configure **Coordination**. It shows three cards, each saying what it starts:

- **Off**: you start each worker yourself. There is no standing chat and no extra row. This is the default when you mark an item as a project.
- **Manager**: starts a Manager chat that dispatches one worker per item and reports to you.
- **Coordinator**: starts a Coordinator chat that dispatches workers and can also land code itself.

The selected card takes its role colour along its edge (see [Colours](#colours)). From the keyboard, Tab to the cards and use the arrow keys to choose the next or previous one. Picking a card on an item that is not yet a project also makes it a project. Choosing **Manager** or **Coordinator** adds a launch row under the project in the outline. Select the row and send the first message, or right-click it and choose **Start Manager** to start its Manager or Coordinator. The Coordinator row's menu entry is also labelled **Start Manager** for now. A new Manager selection saves delegation as enabled.

For older projects with no saved mode, Mast treats a recorded Manager history as Manager with delegation disabled. The setting is synced with the project. Project blueprints carry the stored setting to new projects. Role chats and history belong to the original project.

Turning a project back into an ordinary item clears its Coordination setting, so marking it as a project again starts from its history: Manager if it has had a Manager, otherwise Off. If the item still has a running Manager or Coordinator when you mark it, Mast keeps that chat only when the mode you choose matches it; otherwise it tells you which mode to choose or to end the chat first.

Set coordination on the device hosting the Space. While a Manager holds the role, starts, or hands off, Mast keeps the project in Manager mode.

An authorized admin chat or the Personal Assistant can use `setProjectCoordination` with a project ID, a stable operation ID, and a mode such as `{"kind":"manager","delegate":true}` or `{"kind":"off"}`. The tool opens a Required Action unless it can verify the exact request in that chat. To authorize the change in chat, type `Set project coordination for PROJECT_ID to Manager with delegation.` and cite that message when calling the operation. After approving a Required Action, the chat retries the same operation.

## Set role

Right-click a work item and choose **Set Role…**, near the top of the menu. A popover opens beside the row and does not dim the rest of the window. It shows a card for each role, the chain the new role would report to, and how much context it starts with. Use the arrow keys or Tab to switch cards and Enter to start. Press Esc or click outside the popover to close it.

Choose **New chat** to continue in Start Chat, or **Existing…** to give the role to one of the Space's ordinary chats. If Mast would refuse the role, the popover shows the reason in place and Start stays off. A role is refused when:

- the item sits under a Coordinator, which cannot start sub-roles;
- its Workers would be deeper than three levels below the Manager;
- the Lead above it already has two sub-roles;
- the project already runs four Leads and Coordinators.

## Colours

In **Settings → Appearance → Role colours**, choose a highlight (a slim accent strip along the row edge) and border for each role: Coordinator, Manager, Lead, Verifier, Reviewer and Worker, plus pinned chats. Each role starts on a distinct theme colour. Use the theme defaults, choose a preset, or enter custom hex colours. Custom colours can have separate light and dark values. Turn on **Same for both** to share one value.

Choose **Off** to remove a border. A pinned role keeps its role highlight and uses the pinned border when enabled. The preview updates in the current appearance and flags similar highlights and low-contrast borders. A role's **Reset** clears that role's overrides; **Reset to defaults** clears all of them and turns the Worker colour off.

Worker rows stay plain by default. Turn on **Worker colour** in the Worker entry to give them a rail; the setting persists. Settings saved with the old Item Manager key load as Lead.
