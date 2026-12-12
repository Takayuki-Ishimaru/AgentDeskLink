function interact(
  action,
  url,
  label,
  name,
  usesAriaLabel,
  publishedLabel,
  value,
  referenceId,
  referenceNode,
  related,
  selectors = null,
  consequential = null,
  verifyOnly = false,
  submitClick = false,
  submitButton = null,
) {
  // The browser binds `this` to the observed backend node in its isolated world.
  const element = this;
  if (action === 'arm_click' || action === 'arm_hover') {
    const probe = action === 'arm_hover' ? 'measure_hover' : 'measure_click';
    return globalThis.adlTrustedClick(action === 'arm_hover' ? 'arm_hover' : 'arm', () =>
      interact.call(
        element,
        probe,
        url,
        label,
        name,
        usesAriaLabel,
        publishedLabel,
        value,
        referenceId,
        referenceNode,
        related,
        selectors,
        consequential,
      ),
    );
  }
  if (action === 'arm_press') {
    return globalThis.adlTrustedKeys(
      'arm',
      () =>
        interact.call(
          element,
          'measure_press',
          url,
          label,
          name,
          usesAriaLabel,
          publishedLabel,
          value,
          referenceId,
          referenceNode,
          related,
          selectors,
          consequential,
          false,
          false,
          submitButton,
        ),
      value,
      related?.binding,
      submitButton,
    );
  }
  if (action === 'tab_target') {
    const measure = interact.call(
      element,
      'measure_press',
      url,
      label,
      name,
      usesAriaLabel,
      publishedLabel,
      value,
      referenceId,
      referenceNode,
      related,
      selectors,
      consequential,
    );
    return measure?.next ?? null;
  }
  if (action === 'pin_tab_endpoint') {
    return globalThis.adlTrustedKeys('pin_tab', () =>
      interact.call(
        element,
        'verify_tab_endpoint',
        url,
        label,
        name,
        usesAriaLabel,
        publishedLabel,
        value,
        referenceId,
        referenceNode,
        related,
        selectors,
        consequential,
      ),
    );
  }
  const tabEndpoint = action === 'verify_tab_endpoint';
  const tabSchedule = action === 'tab_schedule';
  if (tabEndpoint || tabSchedule) action = 'measure_press';
  const read = (prototype, property, receiver) => Reflect.get(prototype, property, receiver);
  const stateAction = action === 'check' || action === 'select';
  const extraProof = action === 'measure_press' || action === 'measure_hover';
  const attribute = (node, key) => Element.prototype.getAttribute.call(node, key);
  const matches = (node, selector) => Element.prototype.matches.call(node, selector);
  const flag = (node, key) => attribute(node, key)?.trim().toLowerCase() === 'true';
  const sensitiveLabel =
    /(?:^|[^a-z0-9])(?:password|passwd|pwd|passcode|secret|token|api[ _-]*key|access[ _-]*(?:key|token)|refresh[ _-]*token|private[ _-]*key|credentials?|authorization|auth|bearer|otp|cvv|cvc|session[ _-]*(?:id|token|key|cookie)|ssn|one[ _-]*time(?:[ _-]*(?:password|code))?|credit[ _-]*card|card[ _-]*number|cc[ _-]*(?:number|csc))(?=$|[^a-z0-9])|^(?:key|cookie|session|pin)(?:[ _-]*(?:id|value))?$|パスワード|暗証番号|認証(?:コード|情報|トークン|キー)|ワンタイム(?:パスワード|コード)|秘密鍵|秘密キー|シークレット|アクセストークン|APIキー/iu;
  const splitCase = text => text.replace(/([a-z0-9])([A-Z])/g, '$1 $2');
  const legacyWords = text =>
    splitCase(text.normalize('NFKC').replace(/([A-Z])([A-Z][a-z])/g, '$1 $2'))
      .replace(/([A-Za-z])([0-9])/g, '$1 $2')
      .replace(/([0-9])([A-Za-z])/g, '$1 $2');
  const hasSensitiveLabel = hints =>
    hints.some(hint => hint !== null && (hint.length >= 512 || sensitiveLabel.test(legacyWords(hint.trim()))));
  const deniedName = text =>
    consequential !== null && (text.length > 8192 || new RegExp(consequential.name, 'iu').test(text));
  // A forward Tab may start from or arrive at a control in an open shadow tree.
  const tabKey = action === 'measure_press' && value === 'Tab';
  const rootOf = node => Node.prototype.getRootNode.call(node);
  const openTree = node => {
    for (let depth = 0; depth < 32; depth++) {
      const root = rootOf(node);
      if (root === document) return true;
      if (!(root instanceof ShadowRoot) || read(ShadowRoot.prototype, 'mode', root) !== 'open') return false;
      node = read(ShadowRoot.prototype, 'host', root);
    }
    return false;
  };
  const inDocument = node => (tabKey ? openTree(node) : rootOf(node) === document);
  // The frame element that holds the document of `node`: null in the top document, false when the
  // document is nested but its frame element cannot be reached (an opaque or cross-origin frame).
  // The host of a shadow root. A shadow root of another realm (a parent document) is not an instance
  // of this world's ShadowRoot, so the node type decides and the host getter confirms the brand.
  const shadowHost = outer => {
    if (!outer || read(Node.prototype, 'nodeType', outer) !== 11) return null;
    try {
      return read(ShadowRoot.prototype, 'host', outer);
    } catch {
      return null;
    }
  };
  const frameHop = node => {
    const owner = read(Node.prototype, 'ownerDocument', node);
    const view = owner && read(Document.prototype, 'defaultView', owner);
    if (!view || view.parent === view) return null;
    return view.frameElement ?? false;
  };
  const protectedChain = node => {
    for (let depth = 0; node && depth < 128; depth++) {
      if (
        matches(node, '[hidden], [inert], [data-adl-sensitive], [contenteditable], :disabled') ||
        flag(node, 'aria-hidden') ||
        flag(node, 'aria-disabled') ||
        ['secret', 'unknown'].includes(attribute(node, 'data-adl-classification')?.trim().toLowerCase())
      ) {
        return true;
      }
      // A protected shadow host protects its whole shadow tree, and a protected ancestor of a
      // frame element protects the whole nested document.
      const outer = read(Node.prototype, 'parentNode', node);
      let next = read(Node.prototype, 'parentElement', node) ?? shadowHost(outer);
      if (next === null) {
        const hop = frameHop(node);
        if (hop === false) return true;
        next = hop;
      }
      node = next;
    }
    return node !== null;
  };
  // The point of this document, mapped through every frame element up to the top document: each
  // viewport must contain it, and the frame element itself must be what the parent shows there.
  const reachesTop = (px, py, proveHits) => {
    let win = window,
      x = px,
      y = py;
    for (let depth = 0; depth < 16; depth++) {
      if (!(x >= 0 && y >= 0 && x < win.innerWidth && y < win.innerHeight)) return false;
      if (win.parent === win) return true;
      const host = win.frameElement;
      if (!host) return false;
      const box = Element.prototype.getBoundingClientRect.call(host);
      x += box.x + read(Element.prototype, 'clientLeft', host);
      y += box.y + read(Element.prototype, 'clientTop', host);
      const owner = read(Node.prototype, 'ownerDocument', host);
      if (proveHits) {
        const top = Document.prototype.elementFromPoint.call(owner, x, y);
        if (top !== host || protectedChain(top)) return false;
      }
      win = read(Document.prototype, 'defaultView', owner);
    }
    return false;
  };
  const inViewport = node => {
    const box = Element.prototype.getBoundingClientRect.call(node);
    return box.width > 0 && box.height > 0 && reachesTop(box.x + box.width / 2, box.y + box.height / 2, false);
  };
  // elementFromPoint stops at the outermost shadow host: descend through open trees.
  const hitAt = (x, y) => {
    let hit = Document.prototype.elementFromPoint.call(document, x, y);
    for (let depth = 0; tabKey && hit && depth < 32; depth++) {
      const tree = read(Element.prototype, 'shadowRoot', hit);
      const inner = tree && ShadowRoot.prototype.elementFromPoint.call(tree, x, y);
      if (!inner || inner === hit) break;
      hit = inner;
    }
    return hit;
  };
  // An inline control that wraps lines has a bounding box whose centre can fall between its
  // lines: when the centre does not reach the control, aim at the centre of one of its line boxes.
  const aimAt = (element, round) => {
    const box = Element.prototype.getBoundingClientRect.call(element);
    const at = (left, top, width, height) => {
      const x = left + width / 2,
        y = top + height / 2;
      const px = round ? Math.floor(x) : x,
        py = round ? Math.floor(y) : y;
      return { x: px, y: py, hit: hitAt(px, py) };
    };
    const reaches = hit =>
      hit && (hit === element || Node.prototype.contains.call(element, hit)) && !protectedChain(hit);
    let aim = at(box.x, box.y, box.width, box.height);
    if (box.width > 0 && box.height > 0 && !reaches(aim.hit)) {
      const parts = Element.prototype.getClientRects.call(element);
      const count = Math.min(parts.length, 32);
      for (let index = 0; index < count; index++) {
        const part = DOMRectList.prototype.item.call(parts, index);
        if (part.width <= 0 || part.height <= 0) continue;
        const other = at(part.x, part.y, part.width, part.height);
        if (reaches(other.hit)) {
          aim = other;
          break;
        }
      }
    }
    return { box, x: aim.x, y: aim.y, hit: aim.hit };
  };
  const selectableOption = (option, select) => {
    if (!(option instanceof HTMLOptionElement) || protectedChain(option)) return false;
    for (let node = option; node !== select; node = read(Node.prototype, 'parentElement', node)) {
      if (node !== option && !(node instanceof HTMLOptGroupElement)) return false;
      const style = getComputedStyle(node);
      if (
        style.display === 'none' ||
        style.visibility !== 'visible' ||
        Number(style.opacity) <= 0 ||
        style.contentVisibility === 'hidden' ||
        style.pointerEvents === 'none'
      )
        return false;
    }
    return true;
  };
  const selectOptions = node => read(HTMLSelectElement.prototype, 'options', node);
  const lengthOf = options => read(HTMLCollection.prototype, 'length', options);
  const itemAt = (options, index) => HTMLCollection.prototype.item.call(options, index);
  const optionProp = (option, key) => read(HTMLOptionElement.prototype, key, option);
  if (
    !(element instanceof HTMLElement) ||
    read(Node.prototype, 'ownerDocument', element) !== document ||
    !read(Node.prototype, 'isConnected', element) ||
    read(Document.prototype, 'URL', document) !== url ||
    protectedChain(element) ||
    ((stateAction || extraProof) && !inDocument(element))
  ) {
    return 'stale';
  }
  if (selectors !== null) {
    const root = Node.prototype.getRootNode.call(element);
    const query = root === document ? Document.prototype.querySelector : DocumentFragment.prototype.querySelector;
    const permitted = selectors.some(selector => {
      try {
        if (!matches(element, selector) || query.call(root, selector) !== element) return false;
        const walk = Document.prototype.createTreeWalker.call(document, root, NodeFilter.SHOW_ELEMENT);
        let node = TreeWalker.prototype.nextNode.call(walk);
        let visited = 0;
        let found = 0;
        while (node && visited++ < 5000) {
          if (matches(node, selector) && ++found > 1) return false;
          node = TreeWalker.prototype.nextNode.call(walk);
        }
        return node === null && found === 1;
      } catch {
        return false;
      }
    });
    if (!permitted) return 'denied';
    const pattern = new RegExp(consequential.identifier, 'i');
    const keyword = text => pattern.test(legacyWords(text).replace(/[_-]+/g, ' '));
    if (
      [attribute(element, 'aria-label') || attribute(element, 'id'), attribute(element, 'name')].some(
        text => text && (text.length > 8192 || keyword(text)),
      )
    )
      return 'denied';
  }
  const measureTab = () => {
    if (tabEndpoint) return element;
    // Read the focus navigation scopes of the whole page, starting from the
    // top-level document: HTML orders sequential focus per scope (document,
    // shadow host, slot, nested document) and flattens the scopes in place.
    const STOP = 0,
      SCOPE = 1,
      HOST = 2,
      FRAME = 3,
      OPAQUE = 4;
    // Controllers that change the native order outside tabindex stay unproven.
    const complex =
      'frame,object,embed,fencedframe,portal,details,dialog,[popover],[contenteditable],area,svg a,svg[focusable]';
    const sequential = 'button,input,textarea,select,a[href],audio[controls],video[controls],[tabindex]';
    const viewOf = node => read(Document.prototype, 'defaultView', read(Node.prototype, 'ownerDocument', node));
    const contentOf = frame => {
      try {
        const inner = read(HTMLIFrameElement.prototype, 'contentDocument', frame);
        const view = inner && read(Document.prototype, 'defaultView', inner);
        // Only a document that runs this guard can attest its own focus.
        return view && typeof view.adlTrustedKeys === 'function' && view.adlClosedHosts ? inner : null;
      } catch {
        return null;
      }
    };
    const entries = [],
      members = [],
      views = [],
      roots = [],
      trees = new Map();
    let budget = 2000,
      nextGroup = 0;
    const unproven = () => {
      throw new Error('unproven focus order');
    };
    const add = (node, ...entry) => {
      members.push(node);
      return entries.push(entry) - 1;
    };
    const position = node => {
      // An explicit value places the whole scope, and a negative one removes it.
      const text = attribute(node, 'tabindex');
      if (text === null) return 0;
      if (!/^-?\d{1,5}$/.test(text)) unproven();
      return Number(text) || 0;
    };
    const each = (children, parent) => {
      const length = read(HTMLCollection.prototype, 'length', children);
      for (let index = 0; index < length; index++) visit(HTMLCollection.prototype.item.call(children, index), parent);
    };
    const visit = (node, parent) => {
      const view = viewOf(node);
      if (--budget < 0 || view === null || matches(node, complex)) unproven();
      // Nothing inside an inert subtree takes focus, shadow trees and frames included.
      if (attribute(node, 'inert') !== null) return;
      const style = view.getComputedStyle(node);
      if (
        (style.readingFlow && style.readingFlow !== 'normal') ||
        (style.readingOrder && style.readingOrder !== '0') ||
        (['auto', 'scroll'].includes(style.overflowY) &&
          read(Element.prototype, 'scrollHeight', node) > read(Element.prototype, 'clientHeight', node)) ||
        (['auto', 'scroll'].includes(style.overflowX) &&
          read(Element.prototype, 'scrollWidth', node) > read(Element.prototype, 'clientWidth', node))
      )
        unproven();
      const local =
        read(Element.prototype, 'namespaceURI', node) === 'http://www.w3.org/1999/xhtml'
          ? read(Element.prototype, 'localName', node)
          : '';
      const native = node instanceof view.HTMLElement;
      const tabIndex = native ? read(HTMLElement.prototype, 'tabIndex', node) : -1;
      const shown = Element.prototype.checkVisibility.call(node, { visibilityProperty: true });
      if (local === 'iframe') {
        const inner = contentOf(node);
        if (inner) views.push(read(Document.prototype, 'defaultView', inner));
        // The nested document is one scope at the frame element's
        // position. Without a rendered frame it cannot take focus.
        const rank = position(node);
        if (rank < 0 || !shown) return;
        if (!inner) {
          add(node, parent, OPAQUE, rank, null, false);
          return;
        }
        const scope = add(node, parent, FRAME, rank, null, false);
        const root = read(Document.prototype, 'documentElement', inner);
        if (root) visit(root, scope);
        return;
      }
      const closed = WeakSet.prototype.has.call(view.adlClosedHosts, node);
      const tree = read(Element.prototype, 'shadowRoot', node);
      if (closed || tree) {
        // The shadow tree is one scope at the host's position; the host's
        // own children are reached only through the slots they are assigned to.
        const rank = position(node);
        if (rank < 0) return;
        if (closed) {
          add(node, parent, OPAQUE, rank, null, false);
          return;
        }
        // delegatesFocus hands the host's place to the first focusable
        // area inside; otherwise a host with tabindex is a stop itself.
        const focusable = attribute(node, 'tabindex') !== null && !read(ShadowRoot.prototype, 'delegatesFocus', tree);
        if (focusable && (!native || !shown || matches(node, ':disabled'))) unproven();
        roots.push(tree);
        each(
          read(DocumentFragment.prototype, 'children', tree),
          add(node, parent, focusable ? HOST : SCOPE, rank, null, false),
        );
        return;
      }
      if (local === 'slot' && read(Node.prototype, 'nodeType', Node.prototype.getRootNode.call(node)) === 11) {
        // A slot is a scope of its assigned nodes in flat tree order
        // (Chromium keeps its fallback content in the same scope).
        if (attribute(node, 'tabindex') !== null) unproven();
        const scope = add(node, parent, SCOPE, 0, null, false);
        const assigned = HTMLSlotElement.prototype.assignedNodes.call(node);
        if (assigned.length === 0) {
          each(read(Element.prototype, 'children', node), scope);
          return;
        }
        for (const item of assigned) {
          if (read(Node.prototype, 'nodeType', item) === 1) visit(item, scope);
        }
        return;
      }
      const candidate = matches(node, sequential);
      if ((!native && candidate) || (tabIndex >= 0 && !candidate)) unproven();
      if (candidate && shown && !matches(node, ':disabled,input[type=hidden]')) {
        let group = null,
          checked = false;
        if (node instanceof view.HTMLInputElement && read(HTMLInputElement.prototype, 'type', node) === 'radio') {
          // A radio group is one tree's radios with one form owner and name.
          const name = read(HTMLInputElement.prototype, 'name', node);
          if (name.length > 512) unproven();
          checked = read(HTMLInputElement.prototype, 'checked', node);
          if (name) {
            const root = Node.prototype.getRootNode.call(node);
            const owner = read(HTMLInputElement.prototype, 'form', node);
            if (!trees.has(root)) trees.set(root, new Map());
            const owners = trees.get(root);
            if (!owners.has(owner)) owners.set(owner, new Map());
            const names = owners.get(owner);
            if (!names.has(name)) names.set(name, nextGroup++);
            group = names.get(name);
          } else {
            group = nextGroup++;
          }
        }
        add(node, parent, STOP, tabIndex, group, checked);
      }
      each(read(Element.prototype, 'children', node), parent);
    };
    let top = window,
      active = null;
    try {
      for (let depth = 0; top.parent !== top; depth++) {
        if (depth === 8 || !top.frameElement) return 'stale';
        top = top.parent;
      }
      const page = top.document;
      views.push(top);
      const root = read(Document.prototype, 'documentElement', page);
      if (!root) return 'stale';
      visit(root, -1);
      // The focused area, followed through open shadow trees and nested documents.
      active = read(Document.prototype, 'activeElement', page);
      for (let depth = 0; active && depth < 64; depth++) {
        const tree = read(Element.prototype, 'shadowRoot', active);
        const inner = tree && read(ShadowRoot.prototype, 'activeElement', tree);
        if (inner) {
          active = inner;
          continue;
        }
        const nested = read(Element.prototype, 'localName', active) === 'iframe' ? contentOf(active) : null;
        if (!nested) break;
        active = read(Document.prototype, 'activeElement', nested);
      }
    } catch {
      return 'stale';
    }
    const source = members.indexOf(element);
    if (source < 0 || entries[source][1] !== STOP || entries[source][2] < 0) return 'stale';
    if (verifyOnly) return 'applied';
    if (tabSchedule) return { nodes: entries, source };
    const plan = related?.schedule;
    // Rust supplied the next position for this entire focus scope tree.
    if (
      !plan ||
      plan.source !== source ||
      JSON.stringify(plan.nodes) !== JSON.stringify(entries) ||
      !Number.isInteger(plan.next) ||
      entries[plan.next]?.[1] !== STOP
    )
      return 'stale';
    return { target: element, next: members[plan.next], active, views, roots };
  };
  const hoverLink = action === 'measure_hover' && value !== '';
  const pressLink = action === 'measure_press' && typeof related?.href === 'string';
  if (action === 'restricted_link' || action === 'link_click' || hoverLink || pressLink) {
    if (
      !(element instanceof HTMLAnchorElement) ||
      !Element.prototype.checkVisibility.call(element, { opacityProperty: true, visibilityProperty: true }) ||
      read(HTMLAnchorElement.prototype, 'href', element) !== (pressLink ? related.href : value) ||
      attribute(element, 'download') !== null ||
      ![null, '', '_self'].includes(attribute(element, 'target')) ||
      attribute(element, 'aria-labelledby') !== null
    )
      return 'stale';
    const text = read(HTMLElement.prototype, 'innerText', element);
    const ariaLabel = attribute(element, 'aria-label');
    if (
      hasSensitiveLabel([
        text,
        ariaLabel,
        ...['id', 'name', 'title', 'placeholder', 'autocomplete'].map(key => attribute(element, key)),
      ])
    )
      return 'stale';
    if (deniedName(ariaLabel || text) || deniedName(text)) return 'denied';
    if (action === 'restricted_link') return 'applied';
    if (
      !inDocument(element) ||
      !(ariaLabel || text).trim() ||
      (ariaLabel || text).trim().length > 160 ||
      (ariaLabel || text).trim().replace(/\s+/g, ' ') !== label.trim().replace(/\s+/g, ' ') ||
      getComputedStyle(element).pointerEvents === 'none' ||
      attribute(element, 'ping') !== null ||
      attribute(element, 'attributionsrc') !== null
    )
      return 'stale';
    const base = Document.prototype.querySelector.call(document, 'base[target]');
    if (base && !['', '_self'].includes(attribute(base, 'target'))) return 'stale';
    const { box: rect, x, y, hit } = aimAt(element, hoverLink);
    if (
      rect.width <= 0 ||
      rect.height <= 0 ||
      !hit ||
      (hit !== element && !Node.prototype.contains.call(element, hit)) ||
      protectedChain(hit)
    )
      return 'stale';
    if (pressLink) {
      if (value === 'Tab') return measureTab();
      if (value !== 'Enter' || read(Document.prototype, 'activeElement', document) !== element) return 'stale';
      return verifyOnly ? 'applied' : element;
    }
    if (verifyOnly) return 'applied';
    if (hoverLink) return { hit, owner: element, point: [x, y], rect: [rect.x, rect.y, rect.width, rect.height] };
    const original = new MouseEvent('click', {
      bubbles: true,
      cancelable: true,
      composed: true,
      view: window,
      button: 0,
      detail: 1,
    });
    let observed = false;
    let ambiguous = false;
    const observeClick = event => {
      const target = read(Event.prototype, 'target', event);
      if (event === original && target === element) observed = true;
      else if (target === element || (target instanceof Element && Element.prototype.closest.call(target, 'a[href]')))
        ambiguous = true;
    };
    EventTarget.prototype.addEventListener.call(window, 'click', observeClick, true);
    try {
      EventTarget.prototype.dispatchEvent.call(element, original);
    } finally {
      EventTarget.prototype.removeEventListener.call(window, 'click', observeClick, true);
    }
    if (!observed || ambiguous) return 'link_unobserved';
    return read(Event.prototype, 'defaultPrevented', original) ? 'link_prevented' : 'applied';
  }
  if (action === 'choices') {
    if (
      !(element instanceof HTMLSelectElement) ||
      Node.prototype.getRootNode.call(element) !== document ||
      read(HTMLSelectElement.prototype, 'multiple', element)
    )
      return [];
    const options = selectOptions(element);
    const count = lengthOf(options);
    if (count !== value.count || count > 10000) return [];
    return value.choices.map(({ index, item }) => {
      const option = itemAt(options, index);
      return (
        selectableOption(option, element) &&
        optionProp(option, 'value') === item.value &&
        optionProp(option, 'label') === item.label
      );
    });
  }
  let control;
  // Types whose value the browser sanitizes: a fill that they change is reported, never applied.
  const typedFill = [
    'email',
    'tel',
    'url',
    'number',
    'date',
    'time',
    'datetime-local',
    'month',
    'week',
    'color',
    'range',
  ];
  if (
    (['click', 'measure_click', 'measure_hover'].includes(action) ||
      (action === 'measure_press' && ['Enter', 'Space', 'Tab'].includes(value))) &&
    element instanceof HTMLButtonElement &&
    (read(HTMLButtonElement.prototype, 'type', element) === 'button' ||
      // A holding session may click a submit button: its submission is captured, never sent by the page.
      (submitClick === true && action === 'click' && read(HTMLButtonElement.prototype, 'type', element) === 'submit'))
  ) {
    control = HTMLButtonElement.prototype;
  } else if (
    element instanceof HTMLInputElement &&
    ['fill', 'measure_press', 'check'].includes(action) &&
    (read(HTMLInputElement.prototype, 'type', element) === (action === 'check' ? value.type : 'text') ||
      (action === 'fill' && typedFill.includes(read(HTMLInputElement.prototype, 'type', element))) ||
      (action === 'fill' && selectors !== null && read(HTMLInputElement.prototype, 'type', element) === 'search') ||
      (action === 'measure_press' &&
        value === 'Tab' &&
        ['search', 'checkbox', 'radio'].includes(read(HTMLInputElement.prototype, 'type', element)))) &&
    (action !== 'check' || ['checkbox', 'radio'].includes(value.type))
  ) {
    control = HTMLInputElement.prototype;
  } else if (['fill', 'measure_press'].includes(action) && element instanceof HTMLTextAreaElement) {
    control = HTMLTextAreaElement.prototype;
  } else if (
    (action === 'select' || (action === 'measure_press' && value === 'Tab')) &&
    element instanceof HTMLSelectElement &&
    !read(HTMLSelectElement.prototype, 'multiple', element)
  ) {
    control = HTMLSelectElement.prototype;
  } else {
    return 'stale';
  }
  if (
    ['fill', 'measure_press'].includes(action) &&
    (read(control, 'readOnly', element) || flag(element, 'aria-readonly'))
  ) {
    return 'stale';
  }
  if (
    action === 'measure_press' &&
    element instanceof HTMLInputElement &&
    ['ArrowUp', 'ArrowDown', 'PageUp', 'PageDown', 'Escape', 'Enter', 'Space', 'Tab'].includes(value) &&
    attribute(element, 'list') !== null
  ) {
    return 'stale';
  }
  if (stateAction && flag(element, 'aria-readonly')) return 'stale';
  const secretAutofill = token =>
    ['current-password', 'new-password', 'one-time-code', 'webauthn'].includes(token) || token.startsWith('cc-');
  if (attribute(element, 'autocomplete')?.trim().toLowerCase().split(/\s+/).some(secretAutofill)) {
    return 'stale';
  }
  const form = read(control, 'form', element);
  if (action === 'measure_press' && value === 'Enter' && element instanceof HTMLInputElement && form) {
    // Enter in a field of a form is an implicit submission. It is only an action when a holding
    // session named the form's default button (the one the browser clicks) and it still is.
    const isSubmit = item =>
      item instanceof HTMLButtonElement
        ? read(HTMLButtonElement.prototype, 'type', item) === 'submit'
        : item instanceof HTMLInputElement && read(HTMLInputElement.prototype, 'type', item) === 'submit';
    const members = read(HTMLFormElement.prototype, 'elements', form);
    const count = read(HTMLCollection.prototype, 'length', members);
    let first = null;
    for (let index = 0; index < Math.min(count, 4096) && first === null; index++) {
      const item = HTMLCollection.prototype.item.call(members, index);
      if (isSubmit(item)) first = item;
    }
    let images = false;
    for (const image of Document.prototype.querySelectorAll.call(document, 'input[type="image" i]')) {
      if (read(HTMLInputElement.prototype, 'form', image) === form) images = true;
    }
    if (
      !(submitButton instanceof HTMLElement) ||
      first !== submitButton ||
      images ||
      matches(submitButton, ':disabled') ||
      !read(Node.prototype, 'isConnected', submitButton) ||
      ['formaction', 'formmethod', 'formenctype', 'formtarget'].some(key => attribute(submitButton, key) !== null)
    )
      return 'denied';
  }
  // An inline nested document (srcdoc, blank) has the origin of the page that holds it.
  const documentOrigin = url.startsWith('about:') ? globalThis.origin : new URL(url).origin;
  if (
    form &&
    (protectedChain(form) ||
      documentOrigin === 'null' ||
      new URL(read(HTMLFormElement.prototype, 'action', form)).origin !== documentOrigin)
  ) {
    return 'stale';
  }
  if (attribute(element, 'formaction') !== null || attribute(element, 'formtarget') !== null) {
    return 'stale';
  }
  const normalize = text => {
    if (text.length > 8192) return null;
    const clean = Array.from(text.trim().replace(/[\u0000-\u0008\u000b-\u001f\u007f-\u009f]/g, ''));
    if (referenceId !== null && clean.length > 160) return null;
    return clean.slice(0, 160).join('').replace(/\s+/g, ' ');
  };
  const visible = node =>
    Element.prototype.checkVisibility.call(node, {
      opacityProperty: true,
      visibilityProperty: true,
      contentVisibilityAuto: true,
    });
  const ariaLabel = attribute(element, 'aria-label');
  const labelledBy = attribute(element, 'aria-labelledby');
  let actualLabel = ariaLabel?.trim();
  if (referenceId !== null) {
    const refs = labelledBy?.split(/[ \t\n\r\f]+/).filter(Boolean);
    if (
      refs?.length !== 1 ||
      refs[0] !== referenceId ||
      !(referenceNode instanceof HTMLElement) ||
      Document.prototype.getElementById.call(document, referenceId) !== referenceNode ||
      !read(Node.prototype, 'isConnected', referenceNode) ||
      read(Node.prototype, 'ownerDocument', referenceNode) !== document ||
      !['span', 'div', 'label', 'p'].includes(read(Element.prototype, 'localName', referenceNode)) ||
      attribute(referenceNode, 'aria-label') !== null ||
      attribute(referenceNode, 'aria-labelledby') !== null ||
      protectedChain(referenceNode) ||
      !visible(referenceNode)
    ) {
      return 'stale';
    }
    let count = 0;
    for (
      let child = read(Node.prototype, 'firstChild', referenceNode);
      child;
      child = read(Node.prototype, 'nextSibling', child)
    ) {
      if (++count > 128 || ![3, 8].includes(read(Node.prototype, 'nodeType', child))) return 'stale';
    }
    actualLabel = read(HTMLElement.prototype, 'innerText', referenceNode);
    if (!actualLabel.trim()) return 'stale';
  } else if (labelledBy !== null || Boolean(actualLabel) !== usesAriaLabel) {
    return 'stale';
  }
  if (!actualLabel) {
    if (control === HTMLButtonElement.prototype) {
      actualLabel = read(HTMLElement.prototype, 'innerText', element);
    } else {
      const labels = read(control, 'labels', element);
      const length = read(NodeList.prototype, 'length', labels);
      if (length > 1) return 'stale';
      const associated = NodeList.prototype.item.call(labels, 0);
      if (associated !== publishedLabel) return 'stale';
      if (associated && (protectedChain(associated) || !visible(associated))) return 'stale';
      actualLabel = associated ? read(HTMLElement.prototype, 'innerText', associated) : '';
    }
  }
  // Keep the credential contexts covered by the browser preflight privacy policy.
  const hints = [actualLabel, ariaLabel, ...['id', 'name', 'title', 'placeholder'].map(key => attribute(element, key))];
  if (selectors !== null) {
    hints.push(attribute(element, 'autocomplete'));
    const labels = read(control, 'labels', element);
    const length = read(NodeList.prototype, 'length', labels);
    if (length > 16) return 'stale';
    for (let i = 0; i < length; i++) {
      const associated = NodeList.prototype.item.call(labels, i);
      if (!associated || protectedChain(associated)) return 'stale';
      hints.push(read(HTMLElement.prototype, 'innerText', associated));
    }
  }
  if (hasSensitiveLabel(hints)) return 'stale';
  if (deniedName(actualLabel)) return 'denied';
  if (
    normalize(actualLabel) !== normalize(label) ||
    normalize(attribute(element, 'name') ?? '') !== normalize(name ?? '') ||
    !visible(element) ||
    getComputedStyle(element).pointerEvents === 'none'
  ) {
    return 'stale';
  }
  if (
    (stateAction || extraProof) &&
    (Array.from(actualLabel.trim()).length > 160 || Array.from(attribute(element, 'name') ?? '').length > 160)
  )
    return 'stale';
  if (extraProof && !actualLabel.trim()) return 'stale';
  const measurePointer = action === 'measure_click' || action === 'measure_hover';
  const { box, x, y, hit } = aimAt(element, measurePointer);
  if (box.width <= 0 || box.height <= 0) return 'stale';
  // A control outside the viewport is scrolled into view just before the dispatch (see
  // dom_reveal.js) and proved again then; this check only keeps the other facts.
  if (verifyOnly && !measurePointer && !inViewport(element)) return 'applied';
  if (
    !hit ||
    (hit !== element && !Node.prototype.contains.call(element, hit)) ||
    protectedChain(hit) ||
    !reachesTop(x, y, true)
  ) {
    return 'stale';
  }
  if (measurePointer) {
    if (verifyOnly) return 'applied';
    return { hit, owner: element, point: [x, y], rect: [box.x, box.y, box.width, box.height] };
  }
  if (action === 'measure_press') {
    if (value === 'Tab') return measureTab();
    if (read(Document.prototype, 'activeElement', document) !== element) return null;
    return verifyOnly ? 'applied' : element;
  }
  if (verifyOnly) return 'applied';
  const liveControl = () =>
    read(Node.prototype, 'isConnected', element) &&
    Node.prototype.getRootNode.call(element) === document &&
    read(Document.prototype, 'URL', document) === url &&
    !protectedChain(element);
  // The page may re-render the control as it reacts to the state change. A detached node that still
  // holds the requested state, in the same document, means the change landed and was replaced.
  const stopped = confirmed =>
    !read(Node.prototype, 'isConnected', element) && read(Document.prototype, 'URL', document) === url && confirmed()
      ? 'replaced'
      : 'interrupted';
  const sendStateEvents = confirmed => {
    for (const event of [
      new Event('input', { bubbles: true, composed: true }),
      new Event('change', { bubbles: true }),
    ]) {
      if (!liveControl() || !confirmed()) return stopped(confirmed);
      EventTarget.prototype.dispatchEvent.call(element, event);
    }
    return liveControl() && confirmed() ? 'applied' : stopped(confirmed);
  };
  const set = (prototype, property, next) =>
    Object.getOwnPropertyDescriptor(prototype, property).set.call(element, next);
  if (action === 'check') {
    const before = read(control, 'checked', element);
    if (before !== value.previous) return 'stale';
    if (before === value.checked) return 'applied';
    if (value.type === 'radio') {
      if (!value.checked) return 'unsupported';
      const group = read(control, 'name', element);
      if (group) {
        const peers = Document.prototype.getElementsByName.call(document, group);
        const length = read(NodeList.prototype, 'length', peers);
        if (length > 128) return 'unsupported';
        for (let i = 0; i < length; i++) {
          const peer = NodeList.prototype.item.call(peers, i);
          if (
            peer !== element &&
            peer instanceof HTMLInputElement &&
            Node.prototype.getRootNode.call(peer) === document &&
            read(control, 'type', peer) === 'radio' &&
            read(control, 'form', peer) === form &&
            read(control, 'name', peer) === group &&
            read(control, 'checked', peer)
          )
            return 'unsupported';
        }
      }
    } else if (read(control, 'indeterminate', element)) {
      set(control, 'indeterminate', false);
    }
    set(control, 'checked', value.checked);
    return sendStateEvents(
      () => read(control, 'type', element) === value.type && read(control, 'checked', element) === value.checked,
    );
  }
  if (action === 'select') {
    const options = selectOptions(element);
    const length = lengthOf(options);
    const at = index => itemAt(options, index);
    if (
      length !== value.count ||
      length > 10000 ||
      !Number.isInteger(value.index) ||
      value.index < 0 ||
      value.index >= length ||
      !(related instanceof HTMLOptionElement) ||
      read(control, 'selectedIndex', element) !== (value.previous ?? -1) ||
      at(value.index) !== related ||
      !selectableOption(related, element) ||
      optionProp(related, 'value') !== value.item.value ||
      optionProp(related, 'label') !== value.item.label
    )
      return 'stale';
    let matches = 0;
    for (let i = 0; i < length; i++) {
      const option = at(i);
      if (optionProp(option, 'value') === value.request || optionProp(option, 'label') === value.request) ++matches;
    }
    if (matches !== 1) return 'invalid';
    if (sensitiveLabel.test(value.item.label) || sensitiveLabel.test(value.item.value)) return 'stale';
    set(control, 'selectedIndex', value.index);
    return sendStateEvents(
      () =>
        !read(control, 'multiple', element) &&
        at(value.index) === related &&
        read(control, 'selectedIndex', element) === value.index &&
        selectableOption(related, element) &&
        optionProp(related, 'value') === value.item.value &&
        optionProp(related, 'label') === value.item.label,
    );
  }
  if (action === 'click') {
    HTMLElement.prototype.click.call(element);
  } else {
    const limit = read(control, 'maxLength', element);
    if ((control === HTMLInputElement.prototype && /[\r\n]/.test(value)) || (limit >= 0 && value.length > limit)) {
      return 'invalid';
    }
    const previous = read(control, 'value', element);
    const deleting = value === '' && previous !== '';
    // Clearing a field is a Delete key: keydown first, and a page that cancels it keeps the text.
    if (
      deleting &&
      !EventTarget.prototype.dispatchEvent.call(
        element,
        new KeyboardEvent('keydown', {
          bubbles: true,
          cancelable: true,
          composed: true,
          key: 'Delete',
          code: 'Delete',
        }),
      )
    ) {
      return 'unsupported';
    }
    set(control, 'value', value);
    // The browser sanitizes typed values (a malformed date, a number out of range). A value it
    // changed was not accepted: restore the previous one and report it.
    const accepted = read(control, 'value', element);
    const expected = control === HTMLTextAreaElement.prototype ? value.replace(/\r\n?/g, '\n') : value;
    if (accepted !== expected) {
      set(control, 'value', previous);
      return 'invalid';
    }
    const dispatch = event => EventTarget.prototype.dispatchEvent.call(element, event);
    dispatch(
      new InputEvent('input', {
        bubbles: true,
        composed: true,
        inputType: deleting ? 'deleteContentForward' : 'insertReplacementText',
      }),
    );
    if (deleting && liveControl()) {
      dispatch(new KeyboardEvent('keyup', { bubbles: true, composed: true, key: 'Delete', code: 'Delete' }));
    }
    if (liveControl()) dispatch(new Event('change', { bubbles: true }));
  }
  return 'applied';
}
