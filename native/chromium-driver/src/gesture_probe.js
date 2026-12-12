// Runs only in a private isolated world. Page code cannot reach this object or the
// prototypes captured here, and every DOM read goes through the world's own prototypes
// so a form control named "matches" or "closest" cannot shadow it.
(() => {
  const REGION = '[data-adl-sensitive],[data-adl-classification="SECRET" i],[data-adl-classification="UNKNOWN" i]';
  const ANCESTOR_CAP = 128;
  const INTERACTIVE =
    'input,textarea,select,button,a[href],iframe,frame,embed,object,[contenteditable],[data-adl-sensitive],[role="button"],[role="link"],[role="textbox"],[role="searchbox"],[role="combobox"],[role="checkbox"],[role="radio"],[role="switch"],[role="menuitem"],[role="option"],[role="tab"]';
  const CONSEQUENTIAL =
    /(?:password|passwd|passcode|secret|token|credential|authorization|otp|cvv|(?:api|access|private)[_ -]?key|delete|remove|upload|send|submit|purchase|checkout|pay|payment|login|log\s*in|sign\s*in|sign\s*up|register|withdraw|transfer)/i;
  const call = (proto, name, receiver, ...args) => Reflect.apply(Reflect.get(proto, name, receiver), receiver, args);
  const read = (proto, name, receiver) => Reflect.get(proto, name, receiver);
  const all = selector => call(Document.prototype, 'querySelectorAll', document, selector);
  const rectangle = element => {
    const rect = call(Element.prototype, 'getBoundingClientRect', element);
    return { x: rect.x, y: rect.y, width: rect.width, height: rect.height };
  };
  const parent = node =>
    read(Node.prototype, 'parentElement', node) ?? call(Node.prototype, 'getRootNode', node).host ?? null;
  const matches = (node, selector) => call(Element.prototype, 'matches', node, selector);
  const closest = (node, selector) => call(Element.prototype, 'closest', node, selector);
  const attribute = (node, name) => call(Element.prototype, 'getAttribute', node, name);
  let surface = null;

  const stackAt = point => {
    try {
      return Array.from(call(Document.prototype, 'elementsFromPoint', document, point.x, point.y) || []);
    } catch {
      return null;
    }
  };
  const protectedAncestry = node => {
    let region = node;
    for (let depth = 0; region && depth < ANCESTOR_CAP; depth++) {
      if (matches(region, REGION)) return 'blocked_target';
      region = parent(region);
    }
    return region ? 'blocked_target' : 'ok';
  };
  const consequentialAncestry = (node, element) => {
    let ancestor = node;
    let depth = 0;
    while (ancestor && depth++ < 32) {
      let text = '';
      let visits = 0;
      for (
        let child = read(Node.prototype, 'firstChild', ancestor);
        child && text.length <= 512 && visits++ < 64;
        child = read(Node.prototype, 'nextSibling', child)
      ) {
        if (read(Node.prototype, 'nodeType', child) === 3) {
          text += (read(Node.prototype, 'nodeValue', child) ?? '').slice(0, 513 - text.length);
        }
      }
      const name = ['aria-label', 'title', 'id', 'name']
        .map(key => attribute(ancestor, key))
        .concat([text])
        .filter(Boolean)
        .join(' ');
      if (visits > 64 || text.length > 512 || name.length > 2048 || CONSEQUENTIAL.test(name)) {
        return 'blocked_target';
      }
      if (ancestor === element) return 'ok';
      ancestor = read(Node.prototype, 'parentElement', ancestor);
    }
    return ancestor && depth >= 32 ? 'blocked_target' : 'ok';
  };

  globalThis.adlGesture = {
    // Exactly one match is the only unambiguous surface; zero or many never are.
    measure(selector) {
      try {
        const found = all(selector);
        if (found.length !== 1) return { count: found.length };
        return { count: 1, box: rectangle(found[0]) };
      } catch {
        return { count: 0 };
      }
    },
    arm(selector) {
      surface = null;
      try {
        const found = all(selector);
        if (found.length === 1) surface = found[0];
        return { count: found.length };
      } catch {
        return { count: 0 };
      }
    },
    probe(arg) {
      const element = surface;
      if (!element) return { ok: false, reason: 'detached', origin: '', box: null, touch_action: '', dpr: 0 };
      const box = rectangle(element);
      let touchAction = '';
      try {
        touchAction = getComputedStyle(element).getPropertyValue('touch-action');
      } catch {
        touchAction = '';
      }
      let visible = false;
      try {
        visible =
          read(Node.prototype, 'isConnected', element) === true &&
          call(Element.prototype, 'checkVisibility', element, {
            opacityProperty: true,
            visibilityProperty: true,
          }) !== false;
      } catch {
        visible = false;
      }
      let reason = 'ok';
      for (let index = 0; index < arg.points.length && reason === 'ok'; index++) {
        const stack = stackAt(arg.points[index]);
        if (stack === null) {
          reason = 'untestable';
          break;
        }
        const top = stack[0];
        if (!top) {
          reason = 'outside';
          break;
        }
        const inside =
          top === element || call(Node.prototype, 'contains', element, top) || closest(top, arg.selector) === element;
        if (!inside) {
          reason = 'occluded';
          break;
        }
        for (const node of stack) {
          if (protectedAncestry(node) !== 'ok') {
            reason = 'blocked_target';
            break;
          }
          if (arg.all_operations === true) continue;
          if (closest(node, INTERACTIVE) || consequentialAncestry(node, element) !== 'ok') {
            reason = 'blocked_target';
            break;
          }
        }
      }
      return {
        ok: reason === 'ok' && visible,
        reason: visible ? reason : 'invisible',
        origin: location.origin,
        box,
        touch_action: String(touchAction || ''),
        dpr: devicePixelRatio,
      };
    },
  };
  return true;
})();
