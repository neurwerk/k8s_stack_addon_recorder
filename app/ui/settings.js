import {locale} from "./i18n.js";

// Whisper large-v3 tokenizer language codes. Keep model tokens (notably "jw")
// as values; use the system's language names only for display.
const whisperLanguages = `
  af am ar as az ba be bg bn bo br bs ca cs cy da de el en es et eu fa fi fo fr
  gl gu ha haw he hi hr ht hu hy id is it ja jw ka kk km kn ko la lb ln lo lt lv
  mg mi mk ml mn mr ms mt my ne nl nn no oc pa pl ps pt ro ru sa sd si sk sl sn
  so sq sr su sv sw ta te tg th tk tl tr tt uk ur uz vi yi yo yue zh
`.trim().split(/\s+/);

const languageSelect = document.getElementById("language");
const languageNames = new Intl.DisplayNames([locale], {type: "language"});
const languageOptions = whisperLanguages.map(code => new Option(languageNames.of(code), code));
languageOptions.sort((a, b) => a.text.localeCompare(b.text, locale));
languageSelect.append(...languageOptions);
languageSelect.value = "";
document.getElementById("archiveLanguage").append(...languageOptions.map(option => option.cloneNode(true)));
