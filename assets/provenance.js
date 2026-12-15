// Offsets use UTF-16, the same coordinates as browser text selections.
export function textChange(before, after) {
  let start = 0;
  while (start < before.length && start < after.length && before[start] === after[start]) start++;
  const lowSurrogate = (char) => char >= 0xdc00 && char <= 0xdfff;
  if (start && (lowSurrogate(before.charCodeAt(start)) || lowSurrogate(after.charCodeAt(start)))) start--;
  let oldEnd = before.length;
  let newEnd = after.length;
  while (oldEnd > start && newEnd > start && before[oldEnd - 1] === after[newEnd - 1]) {
    oldEnd--;
    newEnd--;
  }
  if (lowSurrogate(after.charCodeAt(newEnd))) {
    oldEnd++;
    newEnd++;
  }
  return [start, oldEnd - start, after.slice(start, newEnd)];
}

export function valueChanges(before, after, path = [], changes = []) {
  if (before === after) return changes;
  if (typeof before === "string" && typeof after === "string") {
    changes.push({ path, splice: textChange(before, after) });
  } else if (Array.isArray(before) && Array.isArray(after)) {
    for (let i = 0; i < Math.min(before.length, after.length); i++) {
      valueChanges(before[i], after[i], [...path, i], changes);
    }
    if (before.length !== after.length) {
      const offset = Math.min(before.length, after.length);
      changes.push({ path, items: [offset, before.length - offset, after.slice(offset)] });
    }
  } else if (before && after && typeof before === "object" && typeof after === "object"
      && !Array.isArray(before) && !Array.isArray(after)) {
    for (const key of new Set([...Object.keys(before), ...Object.keys(after)])) {
      valueChanges(before[key], after[key], [...path, key], changes);
    }
  } else if (after === undefined) {
    changes.push({ path, remove: true });
  } else {
    changes.push({ path, value: after });
  }
  return changes;
}

export function provenance(send, changed, failed) {
  let mode, active, pending, timer, retry;
  const batches = [];

  function setMode(next) {
    if (next && mode && next.version < mode.version) return;
    if (mode?.epoch === next?.epoch && mode?.enabled === next?.enabled) return;
    mode = next;
    changed(next);
  }

  function record(scope, detail) {
    if (!mode?.enabled) return;
    if (pending?.epoch !== mode.epoch) {
      pending = { id: crypto.randomUUID(), epoch: mode.epoch, events: [] };
      batches.push(pending);
    }
    pending.events.push({ ...scope, time: Date.now(), ...detail });
    timer ||= setTimeout(sendPending, 600);
  }

  function sendPending() {
    flush().catch(failed);
  }

  async function flush() {
    clearTimeout(timer);
    clearTimeout(retry);
    timer = retry = undefined;
    pending = undefined;
    if (active) return active;
    active = (async () => {
      while (batches.length) {
        const { id, epoch, events } = batches[0];
        if (pending === batches[0]) pending = undefined;
        try {
          await send(id, { epoch, events });
        } catch (error) {
          if (error.status !== 409) throw error;
          if (mode?.epoch === epoch) setMode({ ...mode, enabled: false });
          failed(error);
        }
        batches.shift();
      }
    })();
    try {
      await active;
    } catch (error) {
      retry = setTimeout(sendPending, 3000);
      throw error;
    } finally {
      active = undefined;
    }
  }

  return { setMode, record, flush, mode: () => mode, pending: () => batches.length > 0, sendPending };
}

export function observeEditorial(element, collector, scope) {
  element.dataset.editorialScope = "";
  const fields = new WeakMap();
  const editable = target => target.closest('[contenteditable="true"]') ||
    (target.matches('input:not([type="password"],[type="file"],[type="hidden"],[type="button"],[type="submit"]), textarea, select') ? target : null);
  const fieldValue = control => control.matches('input[type="checkbox"], input[type="radio"]') ? control.checked : control.value;
  function observe(event) {
    const mode = collector.mode();
    if (!mode?.enabled || !(event.target instanceof Element)) return;
    const control = editable(event.target);
    if (!control || control.closest("[data-editorial-scope]") !== element) return;
    const context = scope();
    const rich = control.hasAttribute("contenteditable");
    let field = fields.get(control);
    if (field?.epoch !== mode.epoch) {
      const label = control.getAttribute("aria-label") || control.labels?.[0]?.textContent?.trim() || control.name;
      const startedWithInput = event.type === "input" || event.type === "change";
      field = { epoch: mode.epoch, id: crypto.randomUUID(), value: rich || startedWithInput ? undefined : fieldValue(control) };
      fields.set(control, field);
      if (!rich) collector.record(context, { type: "field", field: field.id, label });
    }
    const record = detail => collector.record(context, { field: field.id, ...detail });
    switch (event.type) {
      case "keydown":
        record({ type: "key", key: event.key, modifiers: (event.ctrlKey ? "C" : "") + (event.altKey ? "A" : "") +
          (event.shiftKey ? "S" : "") + (event.metaKey ? "M" : ""), repeat: event.repeat || undefined });
        break;
      case "beforeinput":
        record({ type: "input_intent", input: event.inputType, text: event.data });
        break;
      case "compositionupdate":
        record({ type: "composition", text: event.data });
        break;
      case "input":
      case "change": {
        if (rich) break; // ProseMirror records the resulting document steps.
        const value = fieldValue(control);
        if (field.value === value) break;
        record(typeof value === "string" && typeof field.value === "string"
          ? { type: "text_change", splice: textChange(field.value, value) }
          : { type: "value", value });
        field.value = value;
        break;
      }
    }
  }
  for (const type of ["keydown", "beforeinput", "compositionupdate", "input", "change"]) {
    element.addEventListener(type, observe, true);
  }
  return (steps) => {
    const mode = collector.mode();
    if (!mode?.enabled) return;
    collector.record(scope(), { type: "html_steps", steps: steps.map(step => step.toJSON()) });
  };
}
