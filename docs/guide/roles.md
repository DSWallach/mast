# Project coordination

Open a work item's Details and expand **Project** to configure **Coordination**. **Off** is the default when you mark an item as a project. Choose **Manager** to add its launch row, then select the row and send the first message. A new Manager selection saves delegation as enabled.

For older projects with no saved mode, Mast treats a recorded Manager history as Manager with delegation disabled. The setting is synced with the project. Project blueprints carry the stored setting to new projects. Role chats and history belong to the original project.

Set coordination on the device hosting the Space. While a Manager holds the role, starts, or hands off, Mast keeps the project in Manager mode.

An authorized admin chat or the Personal Assistant can use `setProjectCoordination` with a project ID, a stable operation ID, and a mode such as `{"kind":"manager","delegate":true}` or `{"kind":"off"}`. The tool opens a Required Action unless it can verify the exact request in that chat. To authorize the change in chat, type `Set project coordination for PROJECT_ID to Manager with delegation.` and cite that message when calling the operation. After approving a Required Action, the chat retries the same operation.
