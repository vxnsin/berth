// Renders assets/wordmark*.svg and the icons from web/src/glyphs.json.
// Run: node scripts/wordmark.mjs
import { readFileSync, writeFileSync } from "node:fs";

const glyphs = JSON.parse(readFileSync(new URL("../web/src/glyphs.json", import.meta.url), "utf8"));
const RED = "#FF2A2A";
const T = 12;
const STEP = 14;

function tiles(glyph, ox, oy) {
  const out = [];
  glyphs[glyph].forEach((row, y) =>
    [...row].forEach((c, x) => {
      if (c === "X") out.push(`<rect x="${ox + x * STEP}" y="${oy + y * STEP}" width="${T}" height="${T}" rx="1"/>`);
    }),
  );
  return out.join("");
}

function wordmark(ink) {
  const mark = tiles("bollard", 0, 0);
  const letters = [..."berth"].map((ch, i) => tiles(ch, (7 + i * 6) * STEP, 0)).join("");
  const w = (7 + 5 * 6 - 1) * STEP - (STEP - T);
  const h = 7 * STEP - (STEP - T);
  return `<svg xmlns="http://www.w3.org/2000/svg" viewBox="-4 -4 ${w + 8} ${h + 8}" width="${w + 8}" height="${h + 8}" role="img" aria-label="berth">
  <g fill="${RED}">${mark}</g>
  <g fill="${ink}">${letters}</g>
</svg>
`;
}

function icon(bg) {
  const size = 5 * STEP - (STEP - T);
  const pad = 22;
  const box = size + pad * 2;
  const back = bg ? `<rect x="${-pad}" y="${-pad - 7}" width="${box}" height="${box}" rx="18" fill="${bg}"/>` : "";
  return `<svg xmlns="http://www.w3.org/2000/svg" viewBox="${-pad} ${-pad - 7} ${box} ${box}" width="${box}" height="${box}" role="img" aria-label="berth">
  ${back}<g fill="${RED}">${tiles("bollard", 0, 0)}</g>
</svg>
`;
}

writeFileSync(new URL("../assets/wordmark.svg", import.meta.url), wordmark("#0B0B0B"));
writeFileSync(new URL("../assets/wordmark-dark.svg", import.meta.url), wordmark("#E8E8E8"));
writeFileSync(new URL("../assets/icon.svg", import.meta.url), icon(null));
writeFileSync(new URL("../web/public/icon.svg", import.meta.url), icon("#000000"));
