import defaults from "./design-language.json";

export const defaultBackground = "#ffffff";
export const defaultPalette = defaults.palette;
const contentBackground = "var(--content-background,#fff)";

export function rgb(value) {
  return /^#[0-9a-f]{6}$/i.test(value || "") ? value.toLowerCase() : null;
}

function luminance(color) {
  const channel = (start) => {
    const value = Number.parseInt(color.slice(start, start + 2), 16) / 255;
    return value <= 0.04045 ? value / 12.92 : ((value + 0.055) / 1.055) ** 2.4;
  };
  return 0.2126 * channel(1) + 0.7152 * channel(3) + 0.0722 * channel(5);
}

export function contrast(foreground, background) {
  const a = luminance(foreground), b = luminance(background);
  return (Math.max(a, b) + 0.05) / (Math.min(a, b) + 0.05);
}

export function pageInk(background) {
  return contrast("#000000", background) >= contrast(defaultBackground, background)
    ? "#000000" : defaultBackground;
}

export function colorStyle({ foreground, background }) {
  return `color:${foreground};background-color:${background || contentBackground}`;
}

export function readColor(style) {
  const claims = (style || "").trim().replace(/;$/, "").split(";").map((claim) => claim.trim());
  if (claims.length > 2 || !claims[0].startsWith("color:")) return null;
  const opaque = (value) => {
    const color = value.trim();
    const match = /^rgb\(\s*(\d+)\s*,\s*(\d+)\s*,\s*(\d+)\s*\)$/.exec(color);
    return rgb(color) || (match && match.slice(1).every((part) => Number(part) <= 255)
      ? "#" + match.slice(1).map((part) => Number(part).toString(16).padStart(2, "0")).join("") : null);
  };
  const foreground = opaque(claims[0].slice(6));
  if (!foreground) return null;
  if (claims.length === 1) return { foreground, background: null };
  const paper = claims[1].startsWith("background-color:") ? claims[1].slice(17).trim() : "";
  if (paper === contentBackground || paper === "var(--content-background, #fff)") return { foreground, background: null };
  const background = opaque(paper);
  return background ? { foreground, background } : null;
}

export function pageContrastIssue(page, background) {
  const template = document.createElement("template");
  for (const widget of page.rows.flat()) {
    const items = widget.type === "content" ? [widget.html]
      : widget.type === "menu" ? widget.links.flatMap((item) => item.html ? [item.html] : [])
      : widget.type === "blog" ? (widget.posts || []).map((post) => post.html ?? {}) : [];
    const surface = widget.colors?.background || background;
    for (const html of items.flatMap((item) => Object.values(item))) {
      template.innerHTML = html;
      for (const span of template.content.querySelectorAll("span[style]")) {
        const color = readColor(span.getAttribute("style"));
        if (color && contrast(color.foreground, color.background || surface) < 4.5) {
          return color.foreground;
        }
      }
    }
  }
  return null;
}
