export function widthPercent(value) {
  const number = Number(value);
  return Number.isInteger(number) && number >= 1 && number <= 100 ? number : null;
}

export function imageSizer(image, initial, commit, text) {
  const frame = document.createElement("span");
  frame.className = "image-sizer";
  const corner = document.createElement("button");
  corner.type = "button";
  corner.className = "image-size-corner";
  corner.setAttribute("aria-label", text("Resize image"));
  corner.setAttribute("aria-expanded", "false");
  corner.title = text("Drag to resize or use arrow keys");
  corner.textContent = "↘";
  const controls = document.createElement("span");
  controls.className = "image-size-controls";
  controls.id = crypto.randomUUID();
  corner.setAttribute("aria-controls", controls.id);
  controls.hidden = true;
  const label = document.createElement("label");
  const field = document.createElement("input");
  field.type = "number";
  field.min = 1;
  field.max = 100;
  field.step = 1;
  field.inputMode = "numeric";
  const reset = document.createElement("button");
  reset.type = "button";
  reset.textContent = text("Use natural size");
  label.append(text("Image width (%)"), field);
  controls.append(label, reset);
  const status = document.createElement("span");
  status.className = "resize-announcement";
  status.setAttribute("role", "status");
  frame.append(image, corner, controls, status);

  let width;
  let gesture;
  let dragged = false;
  const containingWidth = () => {
    const parent = frame.parentElement;
    if (!parent) return 0;
    const css = getComputedStyle(parent);
    return parent.clientWidth - (parseFloat(css.paddingLeft) || 0) - (parseFloat(css.paddingRight) || 0);
  };
  const measured = () => {
    const available = containingWidth();
    const rendered = frame.getBoundingClientRect().width;
    return available > 0 && rendered > 0 ? Math.max(1, Math.min(100, Math.round(100 * rendered / available))) : 100;
  };
  function update(value) {
    width = widthPercent(value);
    frame.style.width = width === null ? "" : `${width}%`;
    field.value = width ?? measured();
  }
  const apply = (value) => {
    update(value);
    announce();
    commit(width);
  };
  const announce = () => {
    status.textContent = text("Image width (%)") + " " + (width ?? measured()) + "%";
  };

  corner.addEventListener("click", (event) => {
    event.preventDefault();
    if (event.detail && dragged) return;
    controls.hidden = !controls.hidden;
    corner.setAttribute("aria-expanded", String(!controls.hidden));
    if (!controls.hidden) {
      field.value = width ?? measured();
      field.focus();
    }
  });
  corner.addEventListener("keydown", (event) => {
    const steps = { ArrowLeft: -5, ArrowDown: -5, ArrowRight: 5, ArrowUp: 5 };
    if (!Object.hasOwn(steps, event.key) && event.key !== "Home" && event.key !== "End") return;
    event.preventDefault();
    apply(event.key === "Home" ? 1 : event.key === "End" ? 100
      : Math.max(1, Math.min(100, (width ?? measured()) + steps[event.key])));
  });
  field.addEventListener("change", () => {
    if (widthPercent(field.value) !== null) apply(Number(field.value));
    else field.value = width ?? measured();
  });
  reset.addEventListener("click", () => apply(null));
  controls.addEventListener("keydown", (event) => {
    if (event.key !== "Escape") return;
    event.preventDefault();
    event.stopPropagation();
    controls.hidden = true;
    corner.setAttribute("aria-expanded", "false");
    corner.focus();
  });

  corner.addEventListener("pointerdown", (event) => {
    if (event.button !== 0 || gesture) return;
    const available = containingWidth();
    if (available <= 0) return;
    dragged = false;
    gesture = { id: event.pointerId, x: event.clientX, width, available, start: width ?? measured() };
    corner.setPointerCapture?.(event.pointerId);
  });
  corner.addEventListener("pointermove", (event) => {
    if (!gesture || gesture.id !== event.pointerId || event.clientX === gesture.x && !dragged) return;
    dragged = true;
    update(Math.max(1, Math.min(100, Math.round(gesture.start + 100 * (event.clientX - gesture.x) / gesture.available))));
  });
  corner.addEventListener("pointerup", (event) => {
    if (gesture?.id !== event.pointerId) return;
    gesture = null;
    if (dragged) {
      announce();
      commit(width);
    }
  });
  corner.addEventListener("pointercancel", (event) => {
    if (gesture?.id !== event.pointerId) return;
    update(gesture.width);
    gesture = null;
  });
  update(initial);
  return { frame, update };
}
