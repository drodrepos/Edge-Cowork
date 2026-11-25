# Deleted files and file backups

If something goes wrong, there are two ways back: the Trash, and the backup copies the app keeps.

## The Trash

Files the app deletes go to the Trash, and deleting always asks you first. To restore a file, open the Trash in Finder and drag the file to the folder where you want it, or copy it and paste it there. Files the app deletes do not offer the **Put Back** option in the Trash, so dragging or copying is the way to restore them.

## File backups

The app saves copies in two cases:

- **When the task changes a file itself,** for example by editing a document or a spreadsheet, the app first saves a copy of that one file, as it was before the task first changed it.
- **When the task runs a Terminal command,** which its card shows in full, the app first saves a copy of each working folder, with every file and folder inside it, because a command can change any file in them. On your Mac’s own drive, that copy is made instantly and takes almost no extra space until files change.

Copies are kept for 30 days.

- **To get a file back,** open the task’s side panel and choose **Show file backups**. The task’s copies open in Finder. Nothing is restored automatically: copy the file back where you want it.
- **If a copy cannot be saved,** the card says so before anything runs, and you decide whether to go ahead.
- **To see how much space copies use,** or to delete them all, go to **Settings › Folder access › Backups**. **Clear now** deletes every copy, for every task, and cannot be undone.

Files a task made itself have no earlier version, so they have no copy.

## Deleting a task

Deleting a task removes the task itself from this Mac: its conversation, its history and its file backups. This cannot be undone. The files it made or changed in your working folders are not touched; they stay where they are.

Tasks branched from it keep their own copies of its history and backups.
