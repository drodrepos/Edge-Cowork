# Working folders

A task works only in the folders you give it. It can read and change files inside them, and nothing outside them.

## Add a folder to a task

1. Click the folder menu below the message box. It reads **Add folders** until the task has one.
2. Choose **Choose another folder…** and pick the folder.
3. The app asks whether to add it:
   - **Allow** adds the folder to this task.
   - **Always allow** adds it to this task and keeps it on your Always allow list, so later tasks can add it straight from the folder menu without asking again.
   - **Cancel** adds nothing.

A task can have several folders. To take one away from a task, open the folder menu and click the folder’s name.

A new task in a project starts with the project’s folders. See [Tasks, projects and profiles](tasks-projects-profiles.md).

The side panel lists the task’s working folders, each with **Reveal in Finder**.

## Your Always allow list

The folders you marked **Always allow** are listed in **Settings › Folder access**, with when each was last used.

**Revoke** takes a folder off that list, so the next task that wants it asks again. Tasks the folder was already added to keep it. To take it away from one of them, remove it from that task’s folder menu.

## If macOS asks about a folder

macOS protects some places on your Mac, such as the Desktop, Documents and Downloads folders. Choosing a folder yourself counts as your permission, so macOS normally does not ask about a folder you picked for a task, even in one of those places and even after Edge Cowork restarts. Saving an exported transcript works the same way.

If macOS does ask whether Edge Cowork can access one of those places:

- Allowing it lets the app reach that place. The app still works only in the folders you give a task.
- If you choose **Don’t Allow**, tasks cannot use folders in that place. To change your answer later, go to **System Settings › Privacy & Security › Files and Folders** and turn Edge Cowork’s access back on.
