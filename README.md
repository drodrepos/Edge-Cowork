# Edge Cowork

Edge Cowork is a Mac app that provides an open-source, agentic harness for doing your knowledge work with AI. You can use local models running on your Mac, cloud models with your own API keys, or both. It has built-in skills for creating and editing documents, spreadsheets, slide decks and PDFs, and it can help you analyze data and research topics. You can also create custom skills to guide the AI agent’s work in a manner consistent with preferred workflows. Files, task sessions and skills are kept on your computer.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset=".github/images/edge-cowork-dark.png">
  <img alt="The Edge Cowork window on a task: the conversation with its steps and a Word document it made, the task’s folder, approval, model and search menus below the message box, and its progress, working folders and changed files in the side panel." src=".github/images/edge-cowork-light.png">
</picture>

## What it does

- **Works on your files, in the folders you choose.** A task can read and change files only in the working folders you allow it to access.
- **Asks before it changes anything.** A card shows each change before it happens, and you choose Allow, Always allow or Don’t allow. Deleting files and running Terminal commands for you always asks for permission first.
- **Lets you undo.** Deleted files go to the Trash, and before the app first changes a file or runs a command, it creates a backup copy and keeps it for up to 30 days.
- **Makes and edits files.** Built-in skills cover Word documents, spreadsheets, slide decks and PDFs. You can write your own skills, or ask the model to create one for you in any task, either from scratch or from the work just completed.
- **Keeps your work organized.** Each task is one conversation with its own folders and model. Projects group related tasks. Profiles allow you to set different preferences, such as Personal and Work custom instructions, and to keep those tasks apart.
- **Searches the web when you want it to,** through one of the supported search providers in the app. You need an API key for your chosen provider(s), and choose when to turn search on or off for each task.

## Privacy

- Your files and tasks are kept on your Mac.
- A model on your Mac keeps your messages and files on your Mac. A cloud model receives only what a task sends it: your messages, your instructions, and the parts of the files the model reads for the task. Cloud model data privacy and retention policies are governed under your account with that provider.
- API keys are kept in your Mac’s keychain, and each key is sent only to its own provider.
- Edge Cowork performs no user analytics or tracking. If you allow the app to check for updates automatically, it asks GitHub at most once a day whether a newer version exists, and nothing else is sent.

See [Models and what leaves this Mac](docs/models-and-privacy.md) for the details.

## Requirements

- A Mac with Apple silicon, running macOS 26 or later.
- Models that support tool use, from one or both of these:
  - **Local models:** a model server running on your Mac, and a local model with a context window of at least 32K tokens.
  - **Cloud models:** your own API key from a provider that offers an OpenAI-compatible API.

Results vary by model. A model may be capable of tool use and still struggle with longer tasks of many steps, especially a smaller local model (around 8 to 14 billion parameters). If a model struggles, try a different local model of similar size, a larger local model, or a cloud model.

## Install

1. Download the latest `.dmg` from the [Releases page](https://github.com/drodrepos/Edge-Cowork/releases/latest).
2. Open it and drag Edge Cowork to your Applications folder.
3. Open Edge Cowork from Applications, then add a model in **Settings › Models**.

The app is signed with a Developer ID and notarized by Apple. It can check for updates and install them for you, if you allow it to.

## Documentation

The user guide is built into the app, under **Help › Edge Cowork Help**, and is also here:

- [Getting started](docs/getting-started.md)
- [Working folders](docs/working-folders.md)
- [Cards and Always allow](docs/cards-and-always-allow.md)
- [Tasks, projects and profiles](docs/tasks-projects-profiles.md)
- [Skills](docs/skills.md)
- [Models and what leaves this Mac](docs/models-and-privacy.md)
- [Deleted files and file backups](docs/trash-and-backups.md)

Models make mistakes. Review what the app changes before you rely on it or share it, and read the [disclaimer](DISCLAIMER.md).

## Building from source

You need:

- Xcode’s command line tools: `xcode-select --install`.
- Rust, installed with [rustup](https://rustup.rs). The version is pinned in `rust-toolchain.toml`, and rustup installs it the first time you build.
- Node.js, at the version in `.mise.toml`.

```sh
npm ci                                         # install the interface's packages
npm run tauri dev                              # run the app in development
npm test                                       # interface tests
cargo test -p edge-core -p edge-mockoai        # engine tests
npm run tauri build -- --debug --no-bundle     # build the app, then
cargo test -p edge-app                         # test it
```

The code is in four parts. The names after `-p` above are its three Rust packages.

- `crates/edge-core` (package `edge-core`): the agent engine, with no user interface: the model connection, the tools, approvals, storage and the sandbox for commands.
- `crates/edge-mockoai` (package `edge-mockoai`): a scripted model server used by the tests.
- `src-tauri` (package `edge-app`): the Mac app around the engine.
- `src`: the user interface, in React and TypeScript.

A development build keeps its data in `~/.edgecowork`, the same folder an installed copy of Edge Cowork uses. To keep them apart, set `EDGE_DATA_DIR` to another folder’s full path when you start it, for example `EDGE_DATA_DIR="$PWD/.devdata" npm run tauri dev` (`.devdata` is ignored by git). API keys are not kept in that folder: a development build and an installed copy share the same keychain entries.

### Shipping your own build

`.github/workflows/release.yml` builds, signs and notarizes the app when a `v*` tag is pushed, and drafts a GitHub release. A fork that ships its own build should change what identifies this one:

- The app identifier in `src-tauri/tauri.conf.json`, the keychain service name in `crates/edge-core/src/keychain/mod.rs`, and the data folder name in `crates/edge-core/src/storage/paths.rs`, so your build’s settings, keys and tasks stay apart from Edge Cowork’s.
- The update signing key: make your own with `npm run tauri -- signer generate` and put its public key in `src-tauri/tauri.conf.json`.
- The update address in `src-tauri/tauri.release.conf.json`, pointed at your repository. The workflow stops if it points anywhere else.
- Your repository’s secrets: `TAURI_SIGNING_PRIVATE_KEY` and `TAURI_SIGNING_PRIVATE_KEY_PASSWORD` for updates, and `APPLE_CERTIFICATE`, `APPLE_CERTIFICATE_PASSWORD`, `APPLE_SIGNING_IDENTITY`, `APPLE_API_ISSUER`, `APPLE_API_KEY` and `APPLE_API_PRIVATE_KEY` for signing and notarization. Without the Apple secrets, the build is not signed.

## License

Edge Cowork is licensed under the [Apache License, Version 2.0](LICENSE). See [NOTICE](NOTICE).
