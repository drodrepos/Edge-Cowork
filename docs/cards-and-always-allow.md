# Cards and Always allow

Before the app changes a file, a card asks you first. The card names the action and the files it will touch, and the task waits until you answer.

## The approvals menu

The approvals menu below the message box sets how often a task asks. It applies to this task, and a new task starts with the setting you chose last.

- **Ask every time:** every action shows a card first, including reading files, searching the web and reading web pages.
- **Ask to make changes:** reading files in the working folders, searching the web and reading web pages run without a card. Changes, deletions and commands still ask.

You can switch at any time, even while the task works.

## Answering a card

- **Allow** runs this one action.
- **Always allow** runs it, and lets this task do the same kind of action in the same folder without a card for the rest of the task.
- **Don’t allow** stops the action. You can tell the task what to do instead, or leave that empty.

Some actions always ask and never offer **Always allow**:

- Deleting files.
- Running commands.
- Saving a skill, because a skill is read into every later task.
- Reading a web page, when the task is set to **Ask every time**.

## When the task checks in

**Always allow** lets a task make changes without stopping. After 20 such changes in one turn, the task stops and shows a card that says so. **Keep approving** lets the rest of that turn go on without asking.

The same happens after 20 web searches and page reads without a card in one turn. **Keep going** lets the rest of that turn go on.

## Deleting files

A delete card lists each item with its kind and size, and says that items go to the Trash and can be restored. Pressing the Return key on a delete card chooses **Don’t allow**, so a delete is never approved by mistake. See [Deleted files and file backups](trash-and-backups.md).

## Commands

Some work needs a Terminal command, which the app runs for you after you approve it; you never need to open Terminal yourself. The card shows the command and says that it runs offline and can change files only in the task’s working folders.

A command can change or remove files directly, without going through the Trash. So before each command runs, the app saves a copy of each working folder, with every file and folder inside it, and the card says so. On your Mac’s own drive, the copy is made instantly and takes almost no extra space until files change. If a copy cannot be saved, the card says that instead, before anything runs.

## Questions

Sometimes the task asks you a question on a card with a few options. Choose one, or choose **Something else…** and answer in your own words. Then press **Continue**, or **Skip** to let the task go on without an answer.

While a card is up, you can still type a message. It waits until you have answered.
