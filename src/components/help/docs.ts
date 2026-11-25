import gettingStarted from "../../../docs/getting-started.md?raw";
import workingFolders from "../../../docs/working-folders.md?raw";
import cards from "../../../docs/cards-and-always-allow.md?raw";
import trashAndBackups from "../../../docs/trash-and-backups.md?raw";
import tasksProjectsProfiles from "../../../docs/tasks-projects-profiles.md?raw";
import skills from "../../../docs/skills.md?raw";
import modelsAndPrivacy from "../../../docs/models-and-privacy.md?raw";

export interface HelpDoc {
  file: string;
  title: string;
  text: string;
}

export const DOCS: HelpDoc[] = [
  ["getting-started.md", gettingStarted],
  ["working-folders.md", workingFolders],
  ["cards-and-always-allow.md", cards],
  ["trash-and-backups.md", trashAndBackups],
  ["tasks-projects-profiles.md", tasksProjectsProfiles],
  ["skills.md", skills],
  ["models-and-privacy.md", modelsAndPrivacy],
].map(([file, text]) => ({
  file,
  text,
  title: /^# (.+)$/m.exec(text)?.[1] ?? file,
}));

export const DOC_FILES = DOCS.map((d) => d.file);
