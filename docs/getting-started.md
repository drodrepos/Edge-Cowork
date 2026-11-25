# Getting started

Edge Cowork does knowledge work with files on this Mac. It reads, writes and organizes documents, spreadsheets, slide decks, PDFs and other files, and it can search the web. You describe the task, the app does the work, and it asks you before it changes anything.

In these pages, names in bold, such as **New task** or **Settings › Models**, are buttons, menus and settings you will find in the app.

## 1. Add a model

Nothing works until the app has a model. Open **Settings** (⌘,) and choose **Models**.

- **A model on this Mac:** start a model server on this Mac, then choose **Scan for local models**. The app lists the models the server offers; click one to add it.
- **A model on this Mac that the scan does not find,** for example because its server uses an unusual port: choose **Add a local model by address**. Enter a name of your choosing, the address the server shows, such as http://127.0.0.1:8080/v1, and the model’s name as the server lists it.
- **A model in the cloud:** choose **Add a cloud model** and enter the address, model name and API key your provider gives you.

When you add a model, the app checks whether it can use the app’s tools. A model that does not support tools at all is marked as such and cannot be chosen. See [Models and what leaves this Mac](models-and-privacy.md).

## 2. Start a task

Choose **New task** in the sidebar and describe what you want in the message box. Press the Return key to send or Shift-Return for a new line.

Below the message box are four menus for this task:

- **Working folders** (it reads **Add folders** until you add one): the folders the task may use. See [Working folders](working-folders.md).
- **Approvals:** **Ask every time** or **Ask to make changes**. See [Cards and Always allow](cards-and-always-allow.md).
- **Model:** the model this task uses.
- **Web search:** a search provider, or **Search off**.

## 3. Follow the work

Each step the task takes appears as a row, with a tick when it worked, or a cross and the reason when it failed or you did not allow it. When the task needs you, a card appears: approve an action, or answer a question.

You can type while the task works. Your message is marked **Queued** and goes to the model after the current reply. The square button beside the message box stops the task.

Files the task made or changed appear as cards under its reply, with **Open** and **Reveal in Finder**. The side panel, from the button at the top right, shows the task’s progress, its working folders, the files it has changed, and **Show file backups**.

## 4. Check the results

Models make mistakes. Review what the app changes before you rely on it or share it.
