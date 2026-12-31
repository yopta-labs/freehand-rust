// A question is not the composer: changing conversations must not move either draft into the other.
// Keep unsent answers in this window only. Server snapshots never contain other windows' drafts.
const questionCards = (() => {
  const drafts = new Map(), client = crypto.randomUUID();
  let revision = 0;
  function report(session, check) {
    const ids = [];
    for (const [id, draft] of drafts) if (draft.session === session && draft.active) ids.push(id);
    api(`/api/sessions/${session}/questions/drafts`, { client, revision: ++revision, ids, check })
      .catch(e => { if (view.session === session) toast(e.message); });
  }
  const text = (tag, value) => {
    const node = el(tag, "", value);
    node.setAttribute("translate", "no");
    return node;
  };

  function card(session, group) {
    const { id, questions } = group;
    const draft = drafts.get(id) || { session, choices: [], written: [] };
    const form = el("form", "question-card"), head = el("button", "question-head");
    form.dataset.request = id;
    form.autocomplete = "off";
    const fields = el("div", "question-fields"), actions = el("div", "question-actions");
    const status = el("span", "question-status");
    status.setAttribute("role", "status");
    head.type = "button";
    head.append(el("span", "question-mark", "?"), status, icon("down"));
    const expand = (show) => {
      fields.hidden = actions.hidden = !show;
      head.setAttribute("aria-expanded", String(show));
      head.title = show ? "Hide question" : "Show question";
    };
    head.onclick = () => expand(fields.hidden);
    expand(true);
    const skip = el("button", "link skip", questions.length > 1 ? "Skip group" : "Skip");
    const send = el("button", "btn ink", questions.length > 1 ? "Send answers" : "Send answer");
    skip.type = "button";
    const answers = () => questions.map((q, i) => q.options[draft.choices[i]] ?? (draft.written[i] || "").trim());
    const changed = () => {
      drafts.set(id, draft);
      const values = answers(), active = values.some(Boolean);
      send.disabled = !values.every(Boolean) || skip.disabled;
      if (active !== Boolean(draft.active)) {
        draft.active = active;
        report(session);
      }
    };
    questions.forEach((q, i) => {
      const field = el("fieldset"), title = text("legend", q.title), options = el("div", "question-options");
      title.id = `question-${id}-${i}`;
      field.append(title, options);
      const custom = el("textarea");
      custom.rows = 1;
      custom.maxLength = 4000;
      custom.placeholder = "Type your answer…";
      custom.setAttribute("aria-labelledby", title.id);
      custom.value = draft.written[i] || "";
      q.options.forEach((value, j) => {
        const label = el("label"), radio = el("input");
        radio.type = "radio";
        radio.name = `answer-${i}`;
        radio.checked = draft.choices[i] === j;
        radio.onchange = () => {
          draft.choices[i] = j;
          custom.value = draft.written[i] = "";
          changed();
        };
        label.append(radio, text("span", value));
        options.append(label);
      });
      custom.oninput = () => {
        for (const radio of options.querySelectorAll("input")) radio.checked = false;
        draft.choices[i] = null;
        draft.written[i] = custom.value;
        changed();
      };
      field.append(custom);
      fields.append(field);
    });
    async function submit(skipped) {
      if (skip.disabled || (!skipped && send.disabled)) return;
      skip.disabled = send.disabled = true;
      fields.inert = true;
      try {
        await api(`/api/sessions/${session}/questions/${id}`, skipped ? {skip: true} : {answers: answers()});
        drafts.delete(id);
        // The event stream owns removal: a slow POST response must not overwrite a newer group.
      } catch (e) {
        fields.inert = false;
        skip.disabled = false;
        if (form.isConnected) { changed(); toast(e.message); }
      }
    }
    skip.onclick = () => submit(true);
    form.onsubmit = (e) => { e.preventDefault(); submit(false); };
    form.onkeydown = (e) => {
      if (composing(e)) return;
      if (e.key === "Escape") { e.preventDefault(); expand(false); head.focus(); }
      if (e.key === "Enter" && (e.ctrlKey || e.metaKey)) { e.preventDefault(); submit(false); }
    };
    actions.append(skip, send);
    form.append(head, fields, actions);
    form.update = (wait, busy) => {
      const kind = wait ? "waiting" : busy ? "working" : "idle";
      if (kind === form.dataset.phase) return;
      form.dataset.phase = kind;
      status.textContent = wait ? "Waiting for your answer" : busy ? "Still working. Answer when you can."
        : "Answer to continue from here.";
      if (wait) expand(true);
    };
    changed();
    return form;
  }

  function draw(state) {
    const root = $("questions"), groups = state?.questions || [];
    const wanted = new Set(groups.map(g => g.id));
    for (const [id, draft] of drafts) {
      if (draft.session === state?.id && !wanted.has(id)) drafts.delete(id);
    }
    const forms = new Map();
    for (const form of [...root.children]) {
      if (wanted.has(form.dataset.request)) forms.set(form.dataset.request, form);
      else form.remove();
    }
    root.hidden = !groups.length;
    for (const group of groups) {
      const form = forms.get(group.id) || card(state.id, group);
      form.update(group.wait, state.busy);
      if (!form.isConnected) root.append(form);
      if (group.wait && root.firstElementChild !== form) {
        root.prepend(form);
        root.scrollTop = 0;
      }
    }
  }
  draw.report = report;
  return draw;
})();
