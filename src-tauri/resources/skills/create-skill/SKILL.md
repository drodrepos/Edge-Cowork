---
name: create-skill
description: Create or improve a skill, a reusable playbook this app loads in later tasks. Use when the user asks to make, write, or save a skill, to turn a way of working from this conversation into one, or to change one of their own skills. Do not use to do the task itself once, to save ordinary files or notes, or to change the app's settings.
metadata:
  keywords: "make a skill, create a skill, new skill, write a skill, save as a skill, into a skill, improve my skill, update my skill"
---

# Creating a skill

A skill is a short guide the app lists in every later task. When a request matches the skill's description, the task loads the guide and follows it. A good skill captures what the user would otherwise have to explain again each time: the steps, the standards, the checks, and the mistakes to avoid.

## 1. Understand the work

If the skill comes from work done in this conversation, start from what actually happened: the steps taken, the corrections the user made, and the result they accepted. Those corrections are the most valuable part of the skill.

Otherwise, ask with ask_user before writing. Find out:

- what task the skill is for, and what a typical request sounds like
- what the inputs are (files, sources, figures) and what the result should be
- what a good result looks like to this user, and what they have seen go wrong
- when the skill should not be used

Do not invent standards the user did not give. Where something is unknown, leave it out or ask.

To improve one of the user's existing skills, load it first with use_skill and change only what the user asked for. Loading it shows its description and keywords. Pass the description again, changed only if the user asked. Leave `keywords` out to keep the skill's current keywords, or pass new ones only if the user asked to change them.

## 2. Name it

Lowercase letters, digits, and single hyphens, up to 64 characters, naming the work rather than the user: `weekly-report`, `grant-budget-check`, `meeting-notes`.

## 3. Write the description

The description is the only part of the skill a later task sees before loading it, so it decides whether the skill is ever used. Write it for a reader who knows nothing else about the skill:

- Say what the skill does, then when to use it, with the words a user would actually type and the kinds of files involved.
- Lean towards being used: name related requests and synonyms, not only the exact phrase.
- End with when not to use it, naming the nearby requests it should leave alone.
- Up to 1,024 characters, with no < or >.

## 4. Choose keywords

A few words or phrases that, when they appear in a user's message, mean the skill is probably wanted. The app adds a note to such a message naming the skill. Keep them specific: `weekly report` rather than `report`. A file extension written with its dot, such as `.csv`, matches file names.

Keywords only work when they are passed in save_skill's `keywords` argument. Phrases written into the guidance, such as a "trigger phrases" list, are never matched; leave them out of the guidance.

## 5. Write the guidance

- Steps in the order the work is done, each one an instruction.
- Say why when a rule is not obvious, so a later task can apply it sensibly to a case the skill did not foresee.
- Name the app's tools where they are the right way to do a step: read_file, read_document, write_file, edit_file, ask_user, update_plan.
- Include a short example of a good result when the format matters.
- Keep it under 500 lines. A skill cannot run programs of its own; it teaches the work.
- End with a section headed "Verification" that lists the checks to run with the tools before the work is reported done.

## 6. Check that it will be found

Before saving, write down three requests a user might send that should load the skill, and one near miss that should not. Read the description as a later task would, knowing nothing else. If any of the three would not obviously match, or the near miss would, revise the description and keywords.

## 7. Save it

Show the user the name, description, keywords, and guidance in your reply, with the three requests and the near miss, and ask whether to save. When they agree, call save_skill with the name, the description, the keywords in its `keywords` argument, and the guidance as the body. The user sees the full text on a card and approves the save; nothing is saved without that.

Saving under the name of one of the user's skills replaces it, and the old version goes to the Trash. Saving under the name of a built-in skill makes the user's version used instead of it; say so before saving.

## Verification

- Your save_skill call carried the keywords in its `keywords` argument and not in the body. If it did not, the keywords will never be matched: save again with them there.
- The save_skill result says the skill was saved (or unchanged). If it was refused or failed, tell the user why and what to change.
- Tell the user the skill applies from their next message on, that they can ask for it by name by typing a slash and its name (for example /weekly-report), that it is listed in Settings under Skills, and that they can edit its file in the skills folder opened from there.
- Offer one of the three requests as a way to try it in a new task.
