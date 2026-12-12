(() => {
  const get = (prototype, name, receiver) => Reflect.get(prototype, name, receiver);
  const attr = (node, key) => Element.prototype.getAttribute.call(node, key);
  let gesture = null;
  let click = null;
  let keyboard = null;
  let tabEndpoint = null;
  // While a Tab is armed in another document of this page, that document's
  // guard judges the key and focus events that arrive here.
  let remote = null;
  // Shadow hosts whose closed tree the focus order cannot be read through.
  Object.defineProperty(globalThis, 'adlClosedHosts', { value: new WeakSet() });
  // The innermost target: a window listener otherwise sees the shadow host.
  const origin = event => {
    const path = Event.prototype.composedPath.call(event);
    return path.length > 0 ? path[0] : get(Event.prototype, 'target', event);
  };
  const suppress = event => {
    Event.prototype.preventDefault.call(event);
    Event.prototype.stopImmediatePropagation.call(event);
  };
  // Every listener of the window, so that a reopened document gets them back (see below).
  const guards = [];
  const guard = (type, listener) => {
    guards.push([type, listener]);
    EventTarget.prototype.addEventListener.call(window, type, listener, { capture: true });
  };
  let heard = false;
  let sentinel = null;
  const sentinelType =
    'adl-input-' +
    Array.from(crypto.getRandomValues(new Uint8Array(16)), x => x.toString(16).padStart(2, '0')).join('');
  guard(sentinelType, event => {
    if (event === sentinel) {
      heard = true;
      suppress(event);
    }
  });
  const intact = () => {
    heard = false;
    sentinel = new Event(sentinelType);
    EventTarget.prototype.dispatchEvent.call(window, sentinel);
    sentinel = null;
    return heard;
  };
  const currentClick = state => {
    const current = state.probe();
    return current && current.hit === state.hit && current.rect.every((value, index) => value === state.rect[index]);
  };
  const clickEvent = (event, target, state) => {
    const entersOwner =
      state.hoverOnly && target === state.owner && (event.type === 'pointerenter' || event.type === 'mouseenter');
    if (
      state.phase === 'cleanup' ||
      (target !== state.hit && !entersOwner) ||
      get(MouseEvent.prototype, 'clientX', event) !== state.point[0] ||
      get(MouseEvent.prototype, 'clientY', event) !== state.point[1] ||
      !currentClick(state)
    ) {
      suppress(event);
      return;
    }
    switch (event.type) {
      case 'pointermove':
      case 'mousemove':
      case 'pointerover':
      case 'mouseover':
      case 'pointerenter':
      case 'mouseenter':
        if (state.phase === 'hover') {
          state.hovered = true;
          return;
        }
        break;
      case 'pointerdown':
      case 'mousedown':
        if (state.phase === 'press') {
          if (event.type === 'pointerdown') state.pressed = true;
          return;
        }
        break;
      case 'pointerup':
      case 'mouseup':
        if (state.phase === 'release' && state.pressed) {
          if (event.type === 'pointerup') state.released = true;
          return;
        }
        break;
      case 'click':
        if (state.phase === 'release' && state.pressed && state.released && !state.clicked) {
          state.clicked = true;
          return;
        }
        break;
    }
    suppress(event);
  };

  const safe = (element, url) => {
    if (
      !(element instanceof HTMLElement) ||
      !get(Node.prototype, 'isConnected', element) ||
      get(Node.prototype, 'ownerDocument', element) !== document ||
      get(Document.prototype, 'URL', document) !== url ||
      !Element.prototype.checkVisibility.call(element, {
        opacityProperty: true,
        visibilityProperty: true,
        contentVisibilityAuto: true,
      })
    )
      return false;
    let node = element;
    for (let depth = 0; node && depth < 128; depth++) {
      if (
        Element.prototype.matches.call(node, '[hidden], [inert], [data-adl-sensitive], [contenteditable], :disabled') ||
        ['aria-hidden', 'aria-disabled'].some(key => attr(node, key)?.trim().toLowerCase() === 'true') ||
        ['secret', 'unknown'].includes(attr(node, 'data-adl-classification')?.trim().toLowerCase())
      )
        return false;
      node = get(Node.prototype, 'parentElement', node);
    }
    return node === null;
  };
  const measure = (element, url) => {
    if (!safe(element, url)) return null;
    const { x, y, width, height } = Element.prototype.getBoundingClientRect.call(element);
    const cx = Math.floor(x + width / 2),
      cy = Math.floor(y + height / 2);
    if (width < 3 || height < 3 || Document.prototype.elementFromPoint.call(document, cx, cy) !== element) return null;
    return { rect: [x, y, width, height], point: [cx, cy] };
  };
  const label = element => {
    const label = attr(element, 'aria-label') ?? get(HTMLElement.prototype, 'innerText', element);
    if (
      label.length >= 512 ||
      /password|passcode|secret|token|credential|api[ _-]*key|パスワード|認証コード|秘密鍵/i.test(label)
    )
      return null;
    return Array.from(label.trim()).slice(0, 160).join('').replace(/\s+/g, ' ');
  };
  const verify = g => {
    if (
      attr(g.source, 'draggable')?.toLowerCase() !== 'true' ||
      attr(g.target, 'data-adl-drop-target') === null ||
      label(g.source) !== g.sourceLabel ||
      label(g.target) !== g.targetLabel
    )
      return false;
    return [
      [g.source, g.initialSource],
      [g.target, g.initialTarget],
    ].every(([node, previous]) => {
      const current = measure(node, g.url);
      return current && previous.rect.every((n, index) => n === current.rect[index]);
    });
  };
  const listen = event => {
    if (keyboard?.link && event.type === 'click' && !event.isTrusted) {
      reportLinkConflict(keyboard);
    }
    if (!event.isTrusted) return;
    if (keyboard && event.type === 'click') {
      try {
        if (activateWithKey(event, keyboard) || submitWithKey(event, keyboard)) return;
      } catch {}
      if (keyboard.link) reportLinkConflict(keyboard);
      suppress(event);
      return;
    }
    if (!gesture && !click) {
      suppress(event);
      return;
    }
    const target = get(Event.prototype, 'target', event);
    if (click) {
      try {
        clickEvent(event, target, click);
      } catch {
        suppress(event);
      }
      return;
    }
    const g = gesture;
    let allowed = false;
    switch (event.type) {
      case 'pointermove':
      case 'mousemove':
      case 'pointerover':
      case 'mouseover':
      case 'pointerenter':
      case 'mouseenter':
        allowed =
          (g.phase === 'hover' && target === g.source) ||
          (g.phase === 'move' && (target === g.source || target === g.target));
        break;
      case 'pointerdown':
      case 'mousedown':
        allowed = g.phase === 'press' && target === g.source;
        break;
      case 'pointerout':
      case 'mouseout':
      case 'pointerleave':
      case 'mouseleave':
      case 'pointercancel':
      case 'drag':
        allowed = target === g.source || target === g.target;
        break;
      case 'dragstart':
        allowed = g.phase === 'move' && target === g.source && !g.start;
        break;
      case 'dragenter':
        allowed = g.phase === 'enter' && target === g.target;
        break;
      case 'dragover':
        allowed = g.phase === 'over' && target === g.target;
        break;
      case 'dragleave':
        allowed = target === g.target;
        break;
      case 'drop':
        allowed =
          g.phase === 'drop' &&
          target === g.target &&
          !g.dropped &&
          g.over &&
          get(Event.prototype, 'defaultPrevented', g.over);
        break;
      case 'dragend':
        // End Chromium's captured drag without targeting a replacement node.
        if (target === g.source && safe(target, g.url)) {
          g.ended = true;
          return;
        }
        break;
    }
    if (allowed && verify(g)) {
      if (event.type === 'dragstart') g.start = event;
      if (event.type === 'dragover') g.over = event;
      if (event.type === 'drop') g.dropped = true;
      return;
    }
    suppress(event);
  };
  for (const type of [
    'pointermove',
    'mousemove',
    'pointerdown',
    'mousedown',
    'pointerup',
    'mouseup',
    'click',
    'pointerover',
    'mouseover',
    'pointerenter',
    'mouseenter',
    'pointerout',
    'mouseout',
    'pointerleave',
    'mouseleave',
    'pointercancel',
    'dragstart',
    'drag',
    'dragenter',
    'dragover',
    'dragleave',
    'drop',
    'dragend',
    'dblclick',
    'auxclick',
    'contextmenu',
  ]) {
    guard(type, listen);
  }
  Object.defineProperty(globalThis, 'adlTrustedDrag', {
    value: (step, source, target, url, sourceLabel, targetLabel) => {
      if (step === 'finish') {
        gesture = null;
        return true;
      }
      if (step === 'arm' && !gesture && !click && !keyboard && source !== target) {
        const initialSource = measure(source, url),
          initialTarget = measure(target, url);
        if (!initialSource || !initialTarget) return null;
        const g = { source, target, url, sourceLabel, targetLabel, initialSource, initialTarget, phase: 'armed' };
        if (!verify(g)) return null;
        gesture = g;
        return { source: initialSource.point, target: initialTarget.point };
      }
      const g = gesture;
      if (!g || (!g.dropped && !verify(g))) return null;
      if (step === 'state')
        return {
          started: Boolean(g.start && !get(Event.prototype, 'defaultPrevented', g.start)),
          accepted: Boolean(g.over && get(Event.prototype, 'defaultPrevented', g.over)),
          dropped: Boolean(g.dropped),
          ended: Boolean(g.ended),
        };
      if (step === 'over') g.over = null;
      g.phase = step;
      return true;
    },
  });
  Object.defineProperty(globalThis, 'adlTrustedClick', {
    value: (step, probe) => {
      if (!intact()) return null;
      if (step === 'finish') {
        click = null;
        return true;
      }
      if ((step === 'arm' || step === 'arm_hover') && !click && !gesture && !keyboard && typeof probe === 'function') {
        const initial = probe();
        if (!initial || !initial.hit || initial.rect[2] < 3 || initial.rect[3] < 3) return null;
        click = {
          ...initial,
          probe,
          root: get(Document.prototype, 'documentElement', document),
          phase: 'armed',
          hoverOnly: step === 'arm_hover',
        };
        return initial.point;
      }
      if (!click) return null;
      if (get(Document.prototype, 'documentElement', document) !== click.root) return null;
      if (step === 'receipt') return { clicked: Boolean(click.clicked) };
      if (step === 'hover_receipt') return currentClick(click) && Boolean(click.hovered);
      if (step !== 'cleanup' && (!currentClick(click) || (step === 'release' && !click.pressed))) return null;
      click.phase = step;
      return true;
    },
  });

  const keyboardTarget = state => (state.key === 'Tab' && state.phase === 'up' ? state.releaseTarget : state.target);
  const currentKeyboard = (state, target = keyboardTarget(state)) => {
    if (get(Document.prototype, 'documentElement', document) !== state.root) return false;
    const measured = state.probe();
    if (state.key !== 'Tab') return measured === state.target;
    // The destination is pinned in its own document, which may be another frame.
    const pinned = state.peer ? state.peer('endpoint') : tabEndpoint?.probe();
    return (
      measured?.target === state.target &&
      measured.next === state.next &&
      pinned === state.next &&
      measured.active === target
    );
  };
  const unlink = state => {
    for (const view of state?.linked ?? []) {
      try {
        view.adlTrustedKeys('unlink');
      } catch {}
    }
    for (const tree of state?.trees ?? []) {
      for (const type of ['focus', 'focusin']) {
        try {
          EventTarget.prototype.removeEventListener.call(tree, type, listenTreeFocus, { capture: true });
        } catch {}
      }
    }
  };
  const cancelledKey = event => event && get(Event.prototype, 'defaultPrevented', event);
  const reportLinkConflict = state => {
    if (state.linkConflict) return;
    state.linkConflict = true;
    state.linkBinding('conflict');
  };
  const activateWithKey = (event, state) => {
    if (
      !state.activation ||
      state.activationReceipt ||
      get(Event.prototype, 'target', event) !== state.target ||
      !currentKeyboard(state) ||
      get(MouseEvent.prototype, 'detail', event) !== 0 ||
      get(MouseEvent.prototype, 'button', event) !== 0 ||
      ['altKey', 'ctrlKey', 'metaKey', 'shiftKey'].some(name => get(MouseEvent.prototype, name, event))
    )
      return false;
    const enter =
      state.key === 'Enter' &&
      state.phase === 'down' &&
      state.down &&
      !cancelledKey(state.down) &&
      !cancelledKey(state.character);
    const space =
      state.key === 'Space' &&
      state.phase === 'up' &&
      state.up &&
      !cancelledKey(state.down) &&
      !cancelledKey(state.character) &&
      !cancelledKey(state.up);
    if (!enter && !space) return false;
    state.activationReceipt = event;
    return true;
  };
  // The click the browser itself sends to the default button when Enter is pressed in a field of
  // a form (implicit submission): only the one this key press causes, at the button that was named.
  const submitWithKey = (event, state) => {
    if (
      !state.submit ||
      state.submitReceipt ||
      state.key !== 'Enter' ||
      state.phase !== 'down' ||
      get(Event.prototype, 'target', event) !== state.submit ||
      !currentKeyboard(state) ||
      !state.down ||
      !state.character ||
      cancelledKey(state.down) ||
      cancelledKey(state.character) ||
      get(MouseEvent.prototype, 'detail', event) !== 0 ||
      get(MouseEvent.prototype, 'button', event) !== 0 ||
      ['altKey', 'ctrlKey', 'metaKey', 'shiftKey'].some(name => get(MouseEvent.prototype, name, event))
    )
      return false;
    state.submitReceipt = event;
    return true;
  };
  const listenKeys = event => {
    if (!event.isTrusted) return;
    if (!keyboard && remote) {
      try {
        remote.keys(event);
      } catch {
        suppress(event);
      }
      return;
    }
    judgeKeys(event);
  };
  const judgeKeys = event => {
    try {
      const state = keyboard;
      const key = KeyboardEvent.prototype;
      if (
        state &&
        origin(event) === keyboardTarget(state) &&
        currentKeyboard(state) &&
        get(key, 'key', event) === (state.key === 'Space' ? ' ' : state.key) &&
        get(key, 'code', event) === state.key &&
        !['altKey', 'ctrlKey', 'metaKey', 'shiftKey', 'repeat', 'isComposing'].some(name => get(key, name, event))
      ) {
        if (event.type === 'keydown' && state.phase === 'down' && !state.down) {
          state.down = event;
          return;
        }
        if (
          event.type === 'keypress' &&
          ['Enter', 'Space'].includes(state.key) &&
          state.phase === 'down' &&
          state.down &&
          !cancelledKey(state.down) &&
          !state.character
        ) {
          state.character = event;
          return;
        }
        if (event.type === 'keyup' && state.phase === 'up' && state.down && !state.up) {
          state.up = event;
          return;
        }
      }
    } catch {}
    suppress(event);
  };
  for (const type of ['keydown', 'keyup', 'keypress']) {
    guard(type, listenKeys);
  }
  const listenTabFocus = event => {
    if (!event.isTrusted) return;
    if (!keyboard && remote) {
      try {
        remote.focus(event);
      } catch {
        suppress(event);
      }
      return;
    }
    judgeTabFocus(event);
  };
  const judgeTabFocus = event => {
    if (keyboard?.key !== 'Tab' || !['down', 'up', 'cleanup'].includes(keyboard.phase)) return;
    try {
      const state = keyboard;
      const target = origin(event);
      if (state.phase === 'down' && state.down) {
        // Focus entering another document first reaches that document's window.
        if (state.nextView && target === state.nextView && !state.focusSeen) return;
        if (target === state.next && currentKeyboard(state, state.next)) {
          state.focusSeen = true;
          return;
        }
      }
    } catch {}
    keyboard.focusInterrupted = true;
    suppress(event);
  };
  for (const type of ['focus', 'focusin']) {
    guard(type, listenTabFocus);
  }
  // A focus event stops at the shadow root that holds both the old and the
  // new focus, so a move inside one shadow tree never reaches a window.
  const listenTreeFocus = event => {
    if (event.isTrusted) judgeTabFocus(event);
  };
  guard('beforeinput', event => {
    if (!event.isTrusted || !keyboard || !['Enter', 'Space'].includes(keyboard.key)) return;
    try {
      const state = keyboard;
      const type = get(InputEvent.prototype, 'inputType', event);
      const data = get(InputEvent.prototype, 'data', event);
      const expected =
        state.key === 'Space'
          ? type === 'insertText' && data === ' '
          : (state.target instanceof HTMLTextAreaElement ||
              (state.submit && state.target instanceof HTMLInputElement)) &&
            type === 'insertLineBreak' &&
            data === null;
      if (
        !state.activation &&
        !state.editReceipt &&
        state.phase === 'down' &&
        state.character &&
        expected &&
        get(Event.prototype, 'eventPhase', state.character) === Event.NONE &&
        !cancelledKey(state.character) &&
        get(Event.prototype, 'target', event) === state.target &&
        currentKeyboard(state)
      ) {
        state.editReceipt = true;
        return;
      }
    } catch {}
    suppress(event);
  });
  // document.open(), and a document.write() that opens, remove the listeners of this window in
  // every world. In a guarded launch the page's world announces each such call, under names that
  // only the two injected scripts know (guarded_input.rs), at an object whose listeners a reopened
  // document keeps. Before the call: while input is armed in this document it is refused. After
  // it, before any page script runs again: the listeners are put back, ahead of any the page adds.
  const timeline = get(globalThis, 'performance', globalThis);
  EventTarget.prototype.addEventListener.call(timeline, '__ADL_DOCUMENT_NOTICE__', event => {
    if (gesture || click || keyboard || tabEndpoint || remote) Event.prototype.preventDefault.call(event);
  });
  EventTarget.prototype.addEventListener.call(timeline, '__ADL_DOCUMENT_NOTICE__-done', () => {
    if (intact()) return;
    for (const [type, listener] of guards) {
      EventTarget.prototype.addEventListener.call(window, type, listener, { capture: true });
    }
  });
  Object.defineProperty(globalThis, 'adlTrustedKeys', {
    value: (step, probe, key, bindingName, submit) => {
      if (!intact()) return null;
      if (step === 'finish') {
        if (keyboard?.linkBubble)
          EventTarget.prototype.removeEventListener.call(window, 'click', keyboard.linkBubble, false);
        if (keyboard?.linkBindingName) Reflect.deleteProperty(globalThis, keyboard.linkBindingName);
        unlink(keyboard);
        keyboard = null;
        tabEndpoint = null;
        remote = null;
        return true;
      }
      if (step === 'endpoint') return tabEndpoint ? tabEndpoint.probe() : null;
      if (step === 'link') {
        if (
          keyboard ||
          click ||
          gesture ||
          remote ||
          typeof probe?.keys !== 'function' ||
          typeof probe.focus !== 'function'
        )
          return null;
        remote = probe;
        return true;
      }
      if (step === 'unlink') {
        remote = null;
        return true;
      }
      if (step === 'pin_tab' && !keyboard && !click && !gesture && !tabEndpoint && typeof probe === 'function') {
        const target = probe();
        if (
          !(
            target instanceof HTMLInputElement ||
            target instanceof HTMLTextAreaElement ||
            target instanceof HTMLButtonElement ||
            target instanceof HTMLAnchorElement ||
            target instanceof HTMLSelectElement
          )
        )
          return null;
        tabEndpoint = { probe, target };
        return true;
      }
      if (
        step === 'arm' &&
        !keyboard &&
        !click &&
        !gesture &&
        typeof probe === 'function' &&
        [
          'ArrowLeft',
          'ArrowRight',
          'ArrowUp',
          'ArrowDown',
          'Home',
          'End',
          'PageUp',
          'PageDown',
          'Escape',
          'Enter',
          'Space',
          'Tab',
        ].includes(key)
      ) {
        const measured = probe();
        const target = key === 'Tab' ? measured?.target : measured;
        const link = key === 'Enter' && target instanceof HTMLAnchorElement;
        const activation = link || (['Enter', 'Space'].includes(key) && target instanceof HTMLButtonElement);
        if (
          !(
            activation ||
            target instanceof HTMLInputElement ||
            target instanceof HTMLTextAreaElement ||
            (key === 'Tab' &&
              (target instanceof HTMLButtonElement ||
                target instanceof HTMLAnchorElement ||
                target instanceof HTMLSelectElement))
          )
        )
          return null;
        const state = {
          probe,
          key,
          target,
          activation,
          link,
          next: measured?.next,
          root: get(Document.prototype, 'documentElement', document),
          phase: 'armed',
        };
        if (submit !== undefined && submit !== null) {
          if (
            key !== 'Enter' ||
            link ||
            !(target instanceof HTMLInputElement) ||
            !(submit instanceof HTMLButtonElement || submit instanceof HTMLInputElement)
          )
            return null;
          state.submit = submit;
        }
        if (key === 'Tab') {
          const view =
            state.next && get(Document.prototype, 'defaultView', get(Node.prototype, 'ownerDocument', state.next));
          if (!view || remote) return null;
          if (view !== window) {
            if (typeof view.adlTrustedKeys !== 'function') return null;
            state.peer = view.adlTrustedKeys;
            state.nextView = view;
          } else if (state.next !== tabEndpoint?.target) {
            return null;
          }
          if (!currentKeyboard(state)) return null;
          state.trees = [];
          for (const tree of measured.roots) {
            for (const type of ['focus', 'focusin']) {
              EventTarget.prototype.addEventListener.call(tree, type, listenTreeFocus, { capture: true });
            }
            state.trees.push(tree);
          }
          // Every other document of the page defers its events to this guard.
          state.linked = [];
          for (const other of measured.views) {
            if (other === window) continue;
            let linked = false;
            try {
              linked = other.adlTrustedKeys('link', { keys: judgeKeys, focus: judgeTabFocus }) === true;
            } catch {}
            if (!linked) {
              unlink(state);
              return null;
            }
            state.linked.push(other);
          }
        }
        if (link) {
          if (typeof bindingName !== 'string' || typeof globalThis[bindingName] !== 'function') return null;
          state.linkBindingName = bindingName;
          state.linkBinding = globalThis[bindingName];
          state.linkBubble = event => {
            if (keyboard === state && event === state.activationReceipt && !state.linkConflict && !cancelledKey(event))
              state.linkBinding('default');
          };
          EventTarget.prototype.addEventListener.call(window, 'click', state.linkBubble, false);
        }
        keyboard = state;
        return true;
      }
      if (!keyboard) return null;
      if (step === 'cleanup') {
        keyboard.phase = 'cleanup';
        return true;
      }
      if (step === 'up' && keyboard.key === 'Tab' && keyboard.phase === 'down' && keyboard.down) {
        const cancelled = cancelledKey(keyboard.down);
        const target = keyboard.focusSeen ? keyboard.next : keyboard.target;
        if (keyboard.focusInterrupted || (!cancelled && !keyboard.focusSeen) || !currentKeyboard(keyboard, target))
          return null;
        keyboard.releaseTarget = target;
        keyboard.phase = 'up';
        return true;
      }
      if (!currentKeyboard(keyboard)) return null;
      if (step === 'receipt') {
        const complete = Boolean(
          keyboard.down &&
            keyboard.up &&
            (!keyboard.activation ||
              keyboard.activationReceipt ||
              cancelledKey(keyboard.down) ||
              cancelledKey(keyboard.character) ||
              (keyboard.key === 'Space' && cancelledKey(keyboard.up))) &&
            (!keyboard.submit ||
              keyboard.submitReceipt ||
              cancelledKey(keyboard.down) ||
              cancelledKey(keyboard.character)),
        );
        if (!keyboard.link) return complete;
        if (!complete || keyboard.linkConflict) return null;
        return keyboard.activationReceipt && !cancelledKey(keyboard.activationReceipt)
          ? 'link_default'
          : 'link_prevented';
      }
      if (
        (step === 'down' && keyboard.phase === 'armed') ||
        (step === 'up' && keyboard.phase === 'down' && keyboard.down)
      ) {
        keyboard.phase = step;
        return true;
      }
      return null;
    },
  });
})();
