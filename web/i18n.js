// UI chrome only. Messages, code, paths, terminal output and model/provider diagnostics are never translated.
(() => {
  // Base catalogs and matching rules: Microsoft FreeHand 3650ace (MIT), with Freehand Rust UI additions.
  // Match preformatted UI labels only. Captures such as filenames must not be interpreted as templates.
  const patterns = [
    [/^Comment on line (\d+)$/, "Comment on line $1"],
    [/^(\d+) more$/, "$1 more"],
    [/^(\d+) models$/, "$1 models"],
    [/^Add “(.+)”$/, "Add “$1”"],
    [/^View release (v.+)$/, "View release $1"],
    [/^Enter sends · (⌘|Ctrl\+)Enter queues · Shift\+Enter new line$/,
      "Enter sends · $1Enter queues · Shift+Enter new line"],
    [/^(\d+) of (\d+)$/, "$1 of $2"],
    [new RegExp("^(?:The files could not be restored: )?Cannot restore files: nested Git repository at "
      + "([\\s\\S]+)\\. The checkpoint does not contain its files or history\\. "
      + "No files were changed; checkpoints were kept\\. "
      + "Restore other files individually or use Git for this repository\\.$"),
      "Cannot restore files: nested Git repository at $1. The checkpoint does not contain its files or "
      + "history. No files were changed; checkpoints were kept. Restore other files individually or use Git "
      + "for this repository."],
    [/^Read only · (.+)$/, "Read only · $1"],
    [/^Retrying in (\d+)s$/, "Retrying in $1s"],
    [/^Asked (\d+) questions$/, "Asked $1 questions"],
    [/^Reconnecting (\d+\/\d+)$/, "Reconnecting $1"],
    [/^Retrying request (\d+\/\d+)$/, "Retrying request $1"],
    [/^Retrying empty reply (\d+\/\d+)$/, "Retrying empty reply $1"],
    [/^Changes since “(.+)”$/, "Changes since “$1”"],
    [/^(\d+) files? ·$/, "$1 files · ", "$1 file · "],
    [/^since “(.+)”$/, " since “$1”"],
    [/^Worked for (.+)$/, "Worked for $1"],
    [/^(\d+) commands?$/, "$1 commands", "$1 command"],
    [/^(\d+) failed$/, "$1 failed"],
    [/^(\d+) stopped$/, "$1 stopped"],
    [/^Ran (\d+) commands?$/, "Ran $1 commands", "Ran $1 command"],
    [/^· (\d+) failed$/, "· $1 failed"],
    [/^(\d+) files? changed$/, "$1 files changed", "$1 file changed"],
    [/^(\d+) files?$/, "$1 files", "$1 file"],
    [/^(\d+) sessions?$/, "$1 sessions", "$1 session"],
    [/^(\d+)m$/, "$1 min"],
    [/^(\d+)h$/, "$1 h"],
    [/^(\d+)d$/, "$1 d"],
    [new RegExp("^(.+)\\nEither way, commands run with your permissions: Freehand has no sandbox\\. "
      + "Use a container for code you do not trust\\.$"),
      "$1\nEither way, commands run with your permissions: Freehand has no sandbox. Use a container for "
      + "code you do not trust."],
    [new RegExp("^“(.+)”\\nIt is moved to the trash folder in Freehand's home, not erased\\. "
      + "The files it changed stay as they are\\.$"),
      "“$1”\nIt is moved to the trash folder in Freehand's home, not erased. The files it changed stay as "
      + "they are."],
    [/^(\d+) files? restored$/, "$1 files restored", "$1 file restored"],
    [/^Reverted (\d+) files?$/, "Reverted $1 files", "Reverted $1 file"],
    [/^Delete “(.+)”\?$/, "Delete “$1”?"],
    [/^Restore “(.+)”\?$/, "Restore “$1”?"],
    [/^Revert “(.+)”\?$/, "Revert “$1”?"],
    [/^Reverted “(.+)”$/, "Reverted “$1”"],
    [/^Deleted “(.+)”$/, "Deleted “$1”"],
    [/^Restored “(.+)”$/, "Restored “$1”"],
    [/^(\d+) files? put back$/, "$1 files put back", "$1 file put back"],
    [/^The files could not be restored: Cannot restore (.+): a folder is in the way\. No files were changed\.$/,
      "The files could not be restored: Cannot restore $1: a folder is in the way. No files were changed."],
    [/^Model: (.+), for this new session$/, "Model: $1, for this new session"],
    [/^Model: (.+), from your next message$/, "Model: $1, from your next message"],
    [/^“(.+)” is done$/, "“$1” is done"],
    [/^Add to favorites \((.+)\)$/, "Add to favorites ($1)"],
    [/^Remove from favorites \((.+)\)$/, "Remove from favorites ($1)"],
    [/^Hide the sidebar \((.+)\)$/, "Hide the sidebar ($1)"],
    [/^Show the sidebar \((.+)\)$/, "Show the sidebar ($1)"],
    [/^Sessions, projects and actions \((.+)\)$/, "Sessions, projects and actions ($1)"],
    [new RegExp("^((?:OpenAI|Anthropic|OpenRouter|Google Gemini|DeepSeek|Moonshot Kimi|Alibaba Qwen|Z\\.ai GLM"
      + "|Zhipu GLM|MiniMax|xAI|Groq|Mistral)(?: \\(CN\\))?) API key$"), "$1 API key"],
    [/^More providers \((\d+)\)…$/, "More providers ($1)…"],
    [/^New sessions use the (.+) API at (.+)\.$/, "New sessions use the $1 API at $2."],
    [/^New sessions use the (.+) API\.$/, "New sessions use the $1 API."],
    [/^No file has changed since “(.+)”\.$/, "No file has changed since “$1”."],
    [/^\$([\d.,]+) estimated · (\d+) sessions?$/, "USD $1 estimated · $2 sessions",
      "USD $1 estimated · $2 session"],
    [/^([\d,]+) input tokens · ([\d,]+) output tokens$/, "$1 input tokens · $2 output tokens"],
    [/^(.+) in managed workspaces · (.+) disk space available$/, "$1 in managed workspaces · $2 disk space available"],
    [/^(\d+)% left$/, "$1% left"],
    [/^Resets in (.+)$/, "Resets in $1"],
    [/^(\d+)h limit$/, "$1h limit"],
    [/^(\d+)-day limit$/, "$1-day limit"],
    [/^Weekly limit$/, "Weekly limit"],
    [/^(.+) · Through your gateway$/, "$1 · Through your gateway"],
    [/^(.+) · The (.+) API, at (.+)$/, "$1 · The $2 API, at $3"],
    [/^(.+) · The (.+) API$/, "$1 · The $2 API"],
    [/^The (.+) API, through your gateway$/, "The $1 API, through your gateway"],
    [/^The (.+) API, at (.+)$/, "The $1 API, at $2"],
    [/^The (.+) API$/, "The $1 API"],
    [/^New conversation in (.+)$/, "New conversation in $1"],
    [/^Running: (\d+)$/, "Running: $1"],
    [/^Needs review: (\d+)$/, "Needs review: $1"],
    [/^(\d+) conversations? working$/, "$1 conversations working", "$1 conversation working"],
    [/^(\d+) questions for you$/, "$1 questions for you"],
    [/^Questions (\d+–\d+)$/, "Questions $1"],
    [/^Waiting for answers (\d+–\d+)$/, "Waiting for answers $1"],
    [/^(\d+) to answer$/, "$1 to answer"],
    [/^(\d+) conversations? finished since you last looked$/,
      "$1 conversations finished since you last looked", "$1 conversation finished since you last looked"],
    [/^New conversations will use (.+) with (.+)$/, "New conversations will use $1 with $2"],
    [/^Saved (.+) as (.+)'s default; new conversations will use (.+)$/,
      "Saved $1 as $2's default; new conversations will use $3"],
    [/^New conversations will use (.+)$/, "New conversations will use $1"],
    [/^Paste ([A-Z][A-Z0-9_]*)…$/, "Paste $1…"],
    [/^(.+) saved; new conversations will use it$/, "$1 saved; new conversations will use it"],
    [/^Remove (.+)\?$/, "Remove $1?"],
    [/^(.+) removed$/, "$1 removed"],
    [/^(.+) added$/, "$1 added"],
    [/^Put every file back as it was since “(.+)”$/, "Put every file back as it was since “$1”"],
    [/^No file has changed since “(.+)”\. What the model edits shows up here, to review before you keep it\.$/,
      "No file has changed since “$1”. What the model edits shows up here, to review before you keep it."],
    [/^(.+), given to the model at the start of every conversation$/,
      "$1, given to the model at the start of every conversation"],
    [/^Not written yet\. Write (.+) and the model reads it at the start of every conversation\.$/,
      "Not written yet. Write $1 and the model reads it at the start of every conversation."],
    [/^The service could not list models \(HTTP (\d+)\)\. Try again later\.$/,
      "The service could not list models (HTTP $1). Try again later."],
    [new RegExp("^Model list endpoint not found or unsupported \\(HTTP (404|405)\\)\\. "
      + "Check the address; a model ID can still be entered manually\\.$"),
      "Model list endpoint not found or unsupported (HTTP $1). "
      + "Check the address; a model ID can still be entered manually."],
  ];

  const languages = new Map([
    ["en", "English"], ["zh", "简体中文"], ["zh-TW", "繁體中文"], ["ja", "日本語"], ["ko", "한국어"],
    ["es", "Español"], ["fr", "Français"], ["de", "Deutsch"], ["pt-BR", "Português (Brasil)"], ["ru", "Русский"],
    ["it", "Italiano"], ["tr", "Türkçe"], ["vi", "Tiếng Việt"], ["id", "Bahasa Indonesia"],
    ["pl", "Polski"], ["uk", "Українська"],
  ]);
  function browserLanguage() {
    for (const tag of navigator.languages?.length ? navigator.languages : [navigator.language]) {
      const [base] = tag.split("-");
      if (base === "zh") return /^zh-(Hant|TW|HK|MO)\b/i.test(tag) ? "zh-TW" : "zh";
      if (base === "pt") return "pt-BR";
      if (languages.has(base)) return base;
    }
    return "en";
  }
  const originals = new WeakMap();
  let messages = null, scheduled = false, revision = 0;
  function translate(source) {
    if (!messages || typeof source !== "string") return source;
    if (Object.hasOwn(messages, source)) return messages[source];
    const key = source.trim();
    if (key !== source && Object.hasOwn(messages, key)) return messages[key];
    for (const [re, id, singular] of patterns) {
      const match = re.exec(key);
      if (!match) continue;
      // In count labels with two values (cost and sessions), the last capture is the count.
      const name = singular && match.at(-1) === "1" ? singular : id;
      const template = messages[name];
      if (template) return format(template, match);
    }
    // Keyboard shortcuts are platform-specific and are not part of the translated label.
    const shortcut = key.match(/^(.+) (\([^)]+\))$/);
    if (shortcut && Object.hasOwn(messages, shortcut[1])) return `${messages[shortcut[1]]} ${shortcut[2]}`;
    return source;
  }
  // One pass: a branch or title containing “$2” must not be treated as another placeholder.
  function format(template, args) {
    return template.replace(/\$(\d+)/g, (_, index) => args[index]);
  }
  window.freehandI18n = { languages, translate };

  // Keep the English source alongside the last write. A new tooltip or label from the app replaces both.
  function localize(node, key, current) {
    const saved = originals.get(node);
    const previous = saved?.[key];
    const source = previous?.value === current ? previous.source : current;
    // The settings label “Thinking” names an effort level; the same word in a live row names an action.
    const value = messages && source === "Thinking" && node.parentElement?.classList.contains("shimmer")
      ? messages["Thinking (status)"] : source === null ? null : translate(source);
    if (source !== value) {
      if (!saved) originals.set(node, {});
      originals.get(node)[key] = { source, value };
    } else if (previous) delete saved[key];
    if (value === current) return;
    if (key === "text") node.nodeValue = value;
    else node.setAttribute(key, value);
  }
  // the conversation itself is never translated, only the chrome around it (the welcome page, the folded work's
  // summaries, the footers of replies)
  const excluded = "#log .say,#log .you,#log .step:not(.asked),code,pre,.math,"
    + "textarea:not(#input, .question-fields textarea),"
    + ".file-name,.commit-row,.palette-option,#title,.terminal-screen,.d-body,.diagnostic,.model-status,"
    + "#next-question-text,.raw,.receipt .said,#voice-preview,.queue-preview,.queue-body,.file > span,"
    + "#side .name,.project-text,.tab-name,.voice-device,[translate=no],.wb-error";
  const roots = ".web-ref,.code-tools,#side,#head,#drawer,#dialog,dialog,.pop,#findbar,#dock,#notice,#toasts,.termdock,"
    + "#log .welcome,#log details.work > summary,#log .turn > summary,#log .step.asked > summary,"
    + "#log .retry-status,#log .snapshot-warning,"
    + "#log .note.queued,#log .receipt .again,"
    + "#log .transport-warning,#log .foot,#log .ctx,#log .tag,#log .chip,#latest";
  const pending = new Set();
  function update(regions) {
    for (const root of regions) {
      if (!root.isConnected) continue;
      // A closed drawer keeps its previews mounted. Opening it updates the header and schedules another pass.
      if (root.id === "drawer" && root.hidden) continue;
      const walker = document.createTreeWalker(root, NodeFilter.SHOW_TEXT);
      while (walker.nextNode()) {
        const node = walker.currentNode;
        if (node.parentElement?.closest(excluded) && !node.parentElement.closest(".code-tools")) continue;
        localize(node, "text", node.nodeValue);
      }
      for (const node of [root, ...root.querySelectorAll("[placeholder],[aria-label],[title]")]) {
        if (node.closest(excluded) && !node.closest(".code-tools,.web-copy")) continue;
        for (const key of ["placeholder", "aria-label", "title"]) {
          if (key === "title" && node.matches("#side .row, .proj-head")) continue;
          localize(node, key, node.getAttribute(key));
        }
      }
    }
    // Our own text and tooltip writes don't need another frame.
    observer.takeRecords();
    pending.clear();
  }
  const observer = new MutationObserver((changes) => {
    if (!messages) return;
    for (const { target, addedNodes } of changes) {
      const parent = target.nodeType === Node.TEXT_NODE ? target.parentElement : target;
      const root = parent?.closest(roots);
      if (root) { pending.add(root); continue; }
      // A turn can arrive with its summary and footer already inside it.
      for (const node of addedNodes) {
        if (node.nodeType !== Node.ELEMENT_NODE) continue;
        if (node.matches(roots)) pending.add(node);
        for (const child of node.querySelectorAll(roots)) pending.add(child);
      }
    }
    if (!scheduled && pending.size) {
      scheduled = true;
      requestAnimationFrame(() => {
        scheduled = false;
        update(pending);
      });
    }
  });
  observer.observe(document.body, { childList: true, subtree: true, characterData: true,
    attributeFilter: ["placeholder", "aria-label", "title"] });
  window.freehandLanguage = async (value) => {
    const request = ++revision;
    let code = value === "system" ? browserLanguage() : languages.has(value) ? value : "en";
    let pack = null;
    if (code !== "en") {
      try { pack = (await import(`./locale-${code}.js`)).default; }
      catch { code = "en"; }
      // Loading a previous selection must not undo a subsequent one.
      if (request !== revision) return;
    }
    messages = pack;
    document.documentElement.lang = code === "zh" ? "zh-CN" : code;
    const title = $("title");
    if (!view.state?.title && !title.isContentEditable) title.textContent = translate("New conversation");
    title.dataset.archived = pack ? translate("Archived") : "archived";
    update(document.querySelectorAll(roots));
  };
})();
