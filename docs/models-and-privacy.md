# Models and what leaves this Mac

## On this Mac or Cloud

**Settings › Models** marks each model **On this Mac** or **Cloud**, and the model menu below the message box shows which model a task uses.

A model server on another computer, even one on your own network, is added as a cloud model and marked **Cloud**, because what the app sends it leaves this Mac.

## What stays and what leaves

Your files and tasks are kept on this Mac.

When a task uses a cloud model, the app sends your task prompts, your profile instructions, project instructions and the parts of files the model reads to the cloud model provider you chose, under your account with that provider.

When a task uses a model that runs locally on this Mac, all that information stays on this Mac.

If you turn on web search, your searches and the addresses of pages the app reads go to the search provider you chose, even when you use a model running on this Mac.

If you turn on update checks, Edge Cowork asks GitHub at most once a day whether a newer version exists. Like any website visit, this shows GitHub your Mac’s IP address, and nothing else about you or your Mac. Your files, tasks and models are never sent, and Edge Cowork performs no user analytics or tracking.

What each provider keeps, and for how long, depends on its terms and your account with that provider.

## Add a model

In **Settings › Models**:

- **Scan for local models** finds model servers running on this Mac and lists the models they offer. Click one to add it.
- **Add a local model by address** is for a server on this Mac that the scan does not find. The address must be this Mac’s own, such as http://127.0.0.1:8080/v1.
- **Add a cloud model** asks for a name, the address your provider gives for its OpenAI-compatible API (such as https://api.example.com/v1), the model name and your API key. Edge Cowork works with cloud providers that offer this kind of API.

A model on this Mac needs a context window of at least 32,768 tokens (often written as 32K). The context window is how much text the model can take in at once, and you set it in your model server, not in Edge Cowork. The app’s own instructions and its tool descriptions take up about 7,000 to 13,000 tokens before any of your work, so a larger window leaves more room for long files and conversations.

## The tools check

The app’s tools are the actions it takes for you: reading and changing files, making documents and spreadsheets, searching the web and running commands. To do any of that, a model must be able to use these tools. A model that cannot is limited to chatting: it can answer in words, but it cannot read or change your files.

When you add a model, or change its address, model name or API key, the app sends it one short test request to see whether it can use the app’s tools. A line under the model’s name gives the result, which is one of three:

- The model can use the app’s tools, and is ready to use.
- In the test, the model answered in words instead of using a tool. You can still choose it, but it may only be able to chat.
- The model does not support tools, so it cannot be chosen.

For a model that has not been checked yet, or did not pass, a button beside it runs the test: **Check**, or **Check again** once it has been checked.

Results vary by model. A model may be capable of tool use and still struggle with longer tasks of many steps, especially a smaller local model (around 8 to 14 billion parameters). If a model struggles, try a different local model of similar size, a larger local model, or a cloud model.

## Choose a model

A task starts with the Active model, and you can switch its model at any point in the conversation, for example to a more capable model for a harder part of the work. Choosing a model, in the model menu or with **Select** in **Settings › Models**, switches the open task to it and makes it the Active model, which new tasks start with. Each reply shows the name of the model that wrote it.

**Edit** also sets the model’s temperature and how much it thinks before it answers. If unsure, leave them as they are.

## API keys and encrypted connections

Keys for cloud models and search providers are kept in your Mac’s keychain, never in Edge Cowork’s files, and each key is sent only to its own provider. Removing a model or a search provider also deletes its key from the keychain.

The app sends an API key only over an encrypted connection, to an address that starts with https://. The one exception is a model server on this Mac, at an address such as http://127.0.0.1:8080/v1, because a request to this Mac never leaves the computer.

Cloud providers’ addresses already start with https://, so this rule matters mainly for a model server on another computer, such as one on your own network:

- If that server does not need an API key, leave the key empty. A plain http:// address then works.
- If it needs a key, its address must start with https://, and the server must have a certificate issued by a public certificate authority. A certificate is what proves to the app that the address really belongs to that server. Certificates you made yourself, or ones marked as trusted only on this Mac, are not accepted. When a certificate is not accepted, the app reports that it could not reach the model server.

## Web search

The app works with a set list of search providers. To add one, go to **Settings › Web search**, choose **Add search provider**, pick a provider from the **Provider** list, and enter an API key from your account with that provider. Each provider can be added once.

Each task then picks one of the providers you added, or **Search off**, from the web search menu below the message box.

Some cloud models search the web on their own. For those, check **This model searches the web on its own** when you add the model. The web search menu then reads **included with model**, and the app’s own web search is not used.

## Updates

After you agree to the disclaimer, the app asks whether to check for updates on its own. If you choose **Yes, check automatically**, it checks at most once a day: when Edge Cowork opens, and again each day if the app remains open. If you choose **No**, it never checks on its own. You can change this in **Settings › Updates**, and **Check for Updates…** in the Edge Cowork menu checks at any time.

When a check finds an update, a line at the foot of the sidebar names it. Click it to open **Settings › Updates**, where **Download** fetches the update and **Restart to Update** installs it. Nothing is downloaded or installed until you click.

Rarely, an update contains fixes so important that Edge Cowork must update before it can continue. The app then shows only **Update** and **Quit** until it has updated, and **Update** downloads, installs and restarts the app on its own.
