# Roles

## Project coordination

Open a work item's Details and expand **Project** to configure **Coordination**. **Off** is the default when you mark an item as a project. Choose **Manager** to add its launch row, then select the row and send the first message. A new Manager selection saves delegation as enabled.

For older projects with no saved mode, Mast treats a recorded Manager history as Manager with delegation disabled. The setting is synced with the project. Project blueprints carry the stored setting to new projects. Role chats and history belong to the original project.

Turning a project back into an ordinary item clears its Coordination setting, so marking it as a project again starts from its history: Manager if it has had a Manager, otherwise Off. If the item still has a running Manager or Coordinator when you mark it, Mast keeps that chat only when the mode you choose matches it; otherwise it tells you which mode to choose or to end the chat first.

Set coordination on the device hosting the Space. While a Manager holds the role, starts, or hands off, Mast keeps the project in Manager mode.

An authorized admin chat or the Personal Assistant can use `setProjectCoordination` with a project ID, a stable operation ID, and a mode such as `{"kind":"manager","delegate":true}` or `{"kind":"off"}`. The tool opens a Required Action unless it can verify the exact request in that chat. To authorize the change in chat, type `Set project coordination for PROJECT_ID to Manager with delegation.` and cite that message when calling the operation. After approving a Required Action, the chat retries the same operation.

## Colours

In **Settings → Appearance → Role colours**, choose a highlight (a slim accent strip along the row edge) and border for each role: Coordinator, Manager, Lead, Verifier, Reviewer and Worker, plus pinned chats. Each role starts on a distinct theme colour. Use the theme defaults, choose a preset, or enter custom hex colours. Custom colours can have separate light and dark values. Turn on **Same for both** to share one value.

Choose **Off** to remove a border. A pinned role keeps its role highlight and uses the pinned border when enabled. The preview updates in the current appearance and flags similar highlights and low-contrast borders. A role's **Reset** clears that role's overrides; **Reset to defaults** clears all of them and turns the Worker colour off.

Worker rows stay plain by default. Turn on **Worker colour** in the Worker entry to give them a rail; the setting persists. Settings saved with the old Item Manager key load as Lead.
