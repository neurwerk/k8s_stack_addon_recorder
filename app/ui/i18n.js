import de from "./locales/de.js";
import nl from "./locales/nl.js";

// English source strings double as the fallback, so an untranslated message remains readable.
const catalogs = {en: {}, de, nl};
export function preferredLocale(languages) {
  for (const language of languages) {
    const base = language.toLowerCase().split("-")[0];
    if (Object.hasOwn(catalogs, base)) return base;
  }
  return "en";
}

export const locale = preferredLocale(navigator.languages?.length ? navigator.languages : [navigator.language || "en"]);

export function t(source, values) {
  const catalog = catalogs[locale];
  const text = Object.hasOwn(catalog, source) ? catalog[source] : source;
  return values ? text.replace(/\{(\w+)\}/g, (match, key) => values[key] ?? match) : text;
}

export function errorMessage(error) {
  return t(error instanceof Error ? error.message : String(error));
}

export function translateMarkup(doc) {
  doc.documentElement.lang = locale;
  if (locale === "en") return;
  // Translate only the initial app markup, never runtime recordings, captions or device names.
  for (const root of [doc.body, ...Array.from(doc.querySelectorAll("template"), item => item.content)]) {
    const nodes = doc.createTreeWalker(root, NodeFilter.SHOW_TEXT);
    while (nodes.nextNode()) {
      const node = nodes.currentNode;
      const key = node.data.trim();
      if (key && t(key) !== key) node.data = node.data.replace(key, () => t(key));
    }
    for (const element of root.querySelectorAll("[placeholder], [aria-label], [title]")) {
      for (const attr of ["placeholder", "aria-label", "title"]) {
        if (element.hasAttribute(attr)) element.setAttribute(attr, t(element.getAttribute(attr)));
      }
    }
  }
}
