// AgentDeskLink settings panel. This script decides nothing: the host (the Rust sidecar,
// extension_host/panel_render.rs) sends complete render instructions, and the script applies them
// and forwards what the user does. Text only ever lands through textContent and a fixed set of
// attributes; innerHTML is never used.
(function () {
  const vscode = typeof acquireVsCodeApi === 'function' ? acquireVsCodeApi() : null;
  const post = message => {
    if (vscode) vscode.postMessage(message);
  };
  const $ = id => document.getElementById(id);
  const ATTRIBUTES = ['aria-label', 'title', 'placeholder', 'data-done'];
  // One-shot instructions (those with `rev`) that were already applied.
  const applied = new Set();
  // Fields (or groups of fields) the user is typing in: a plain `value` leaves them alone.
  const dirty = new Set();
  const group = el => el.dataset.adlGroup || el.id;
  const read = el => (el.type === 'checkbox' ? el.checked : el.type === 'number' ? el.valueAsNumber : el.value);

  function apply(el, op) {
    if ('text' in op && el.textContent !== op.text) el.textContent = op.text;
    if ('hidden' in op) el.hidden = op.hidden;
    if ('disabled' in op) el.disabled = op.disabled;
    if ('busy' in op) el.setAttribute('aria-busy', String(op.busy));
    if ('checked' in op) el.checked = op.checked;
    if ('open' in op) el.open = op.open;
    for (const [name, value] of Object.entries(op.attrs || {})) {
      if (!ATTRIBUTES.includes(name)) continue;
      if (value === null) el.removeAttribute(name);
      else el.setAttribute(name, value);
    }
  }

  // Keyed rows: a row whose key stays is updated in place, so focus inside it survives a render.
  function rows(list, specs) {
    const old = new Map([...list.children].map(li => [li.dataset.key, li]));
    specs.forEach((spec, index) => {
      let li = old.get(spec.key);
      old.delete(spec.key);
      const tags = spec.cells.map(cell => (cell.tag === 'button' ? 'button' : 'span'));
      if (li && (li.children.length !== tags.length || tags.some((tag, i) => li.children[i].localName !== tag))) {
        li.remove();
        li = null;
      }
      if (!li) {
        li = document.createElement('li');
        li.dataset.key = spec.key;
        for (const tag of tags) li.appendChild(document.createElement(tag));
      }
      if (list.children[index] !== li) list.insertBefore(li, list.children[index] || null);
      li.className = spec.cls || '';
      apply(li, spec);
      spec.cells.forEach((cell, i) => {
        const el = li.children[i];
        el.className = cell.cls || '';
        if (cell.tag === 'button') {
          el.type = 'button';
          el.dataset.adlAction = cell.action;
          el.dataset.adlSend = JSON.stringify(cell.send || {});
        }
        apply(el, cell);
      });
    });
    for (const li of old.values()) li.remove();
  }

  function setValue(el, op) {
    if (!('rev' in op)) {
      if (!dirty.has(group(el))) el.value = op.value;
    } else if (!('if' in op) || el.value.trim() === op.if) {
      el.value = op.value;
    }
    if ('rev' in op) dirty[op.keep ? 'add' : 'delete'](group(el));
  }

  function focus(el) {
    const details = el.closest('details');
    if (details) details.open = true;
    el.scrollIntoView({ block: 'center' });
    el.focus();
  }

  function render(message) {
    document.documentElement.lang = message.lang;
    const ops = message.ops.filter(op => $(op.id) && !('rev' in op && applied.has(op.rev)));
    // The saved values have caught up with what was typed: the edit is over.
    for (const key of [...dirty]) {
      const saved = ops.filter(op => 'value' in op && !('rev' in op) && group($(op.id)) === key);
      if (saved.length && saved.every(op => $(op.id).value.trim() === op.value)) dirty.delete(key);
    }
    for (const op of ops) {
      const el = $(op.id);
      if ('rev' in op) applied.add(op.rev);
      apply(el, op);
      if ('value' in op) setValue(el, op);
      if (op.rows) rows(el, op.rows);
      if (op.focus) focus(el);
    }
    if (message.persist && vscode) vscode.setState({ ...(vscode.getState() || {}), ...message.persist });
  }

  // { type, ...fixed fields of the element, <field name>: value of the element and of those it names }
  function send(el, type) {
    const message = { type, ...JSON.parse(el.dataset.adlSend || '{}') };
    for (const id of [el.id, ...(el.dataset.adlWith || '').split(' ')]) {
      const field = id ? $(id) : null;
      if (field && field.dataset.adlField) message[field.dataset.adlField] = read(field);
    }
    post(message);
  }

  document.addEventListener('click', event => {
    const el = event.target.closest('button[data-adl-action]');
    if (el) send(el, el.dataset.adlAction);
  });
  document.addEventListener('change', event => {
    const el = event.target;
    if (!el.dataset.adlAction || el.localName === 'button') return;
    dirty.delete(group(el));
    send(el, el.dataset.adlAction);
  });
  document.addEventListener('input', event => {
    const el = event.target;
    if (el.type === 'checkbox' || el.localName === 'select') return;
    dirty.add(group(el));
    if (el.dataset.adlInput) send(el, el.dataset.adlInput);
  });
  document.addEventListener('keydown', event => {
    const target = event.key === 'Enter' && event.target.dataset ? $(event.target.dataset.adlEnter || '') : null;
    if (!target) return;
    event.preventDefault();
    target.click();
  });
  window.addEventListener('message', event => {
    const message = event.data;
    if (message && message.type === 'render' && Array.isArray(message.ops)) render(message);
  });

  post({ type: 'ready', state: vscode ? vscode.getState() : null });
})();
