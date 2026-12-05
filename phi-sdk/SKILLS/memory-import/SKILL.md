---
name: memory-import
description: Import durable knowledge from URLs, folders, or files into Phi memory. Use when the user asks to preserve external content as memory.
---

# memory-import

Use this skill to curate durable memory from external sources. Do not treat import as file copying; treat it as selecting long-lived context worth remembering.

## Core rule

Analyze first, ask when focus is unclear, then use native `write` or `edit` for confirmed memories.

## Workflow

1. Identify the source type: URL, local folder, or file.
2. Inspect the source safely and selectively.
3. Build a source profile: summary, detected topics, useful memory areas, and risks/noise.
4. Ask the user what to preserve unless they already gave a clear focus.
5. Resolve the project memory root with `memory_check({})`. Confirm the destination with the user, offering 3 concrete paths if they did not provide one.
6. Apply the write rules below using the confirmed paths, descriptions, tags, source refs, and concise content.
7. Ask before running `memory_sync` unless the user requested sync.

## Source inspection

### URL

- Use `npx defuddle` for extracting readable page content; do not require global installation.
- Use markdown or JSON output depending on the task:
  - `npx defuddle parse <url> --markdown`
  - `npx defuddle parse <url> --json`
- Summarize durable knowledge from the extracted content.
- Do not save full webpage dumps by default.
- Prefer stable concepts, procedures, API usage, decisions, constraints, and project-specific facts.

### Local folder

- Use file listing before reading content.
- Ignore `.git`, `node_modules`, build outputs, hidden files, logs, caches, and generated artifacts.
- Never read `.env` files.
- Sample key files first, then ask before deeper inspection.

### File

- Read the file and determine whether it contains durable memory or temporary content.
- If it has markdown frontmatter, preserve useful metadata but normalize to Phi memory format.

## Questioning rules

Ask a short focus question when the source contains multiple possible memory areas. Present concrete options.

Example:

```txt
I found these possible memory areas:
1. Architecture and module responsibilities
2. Development/test workflow
3. Tool/API usage
4. Project conventions
5. User-facing docs

Which should become long-term memory, and what should I ignore?
```

Do not ask the focus question if the user already specified the scope clearly. Still confirm the final folder/file path unless the user already gave an explicit path.

When asking for the final output path, provide 3 concise alternatives based on the detected topic and existing memory structure:

```txt
Where should I save the generated memory?
1. [folder]/[file].md
2. [folder]/[folder]/[file].md
3. [folder]/[file].md

Pick one, or provide a custom folder/file path.
```

## Metadata rules

- Always generate `description` and `tags` for every memory.
- `description` must be one concise sentence explaining why this memory is useful for future retrieval or agent behavior.
- `tags` must be an array of 2-5 separate, lowercase, short, reusable strings; never use a comma-separated tag string. example: `tags: ["defuddle", "web-scraping", "cli"]`.
- Do not use vague tags like `misc`, `notes`, or `imported` alone.

## Write rules

- Use relative, topic-based `.md` paths under the verified project memory root. Use `core/` for always-needed context, `core/project/` for project-specific context, and existing non-core folders for reference material. Do not create a root-level `project/` folder.
- Reject absolute paths, empty, `.` or `..` path segments, and symlinked destinations. Stop if the project memory root or target cannot be verified.
- For a new file, confirm that it does not exist, then use native `write` with the full Markdown body and YAML frontmatter: `description` as a string, `tags` as a string array, and `created` and `updated` as quoted YYYY-MM-DD dates.
- For an approved update, use native `read` first, then `edit` to merge relevant content and refresh `updated`. Preserve `created` and other existing metadata unless the confirmed change requires updating it.

## Quality bar

A good imported memory is:

- Durable across sessions
- Useful for future agent behavior
- Specific enough to guide action
- Concise enough to avoid noise
- Traceable to source refs

Avoid importing:

- Installation boilerplate unless project-specific
- Marketing copy
- Full source files
- Temporary notes
- Secrets, credentials, tokens, or `.env` content
- Large unfiltered transcripts or generated artifacts

## Related Skills

- `memory-sync`: Sync memory repository changes after imports when the user requests or confirms synchronization.
