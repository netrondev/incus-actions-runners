// Downloads the fonts the page uses to src/fonts (all under the SIL Open Font License).
import fs from "node:fs";
const dir = new URL("./src/fonts/", import.meta.url);
fs.mkdirSync(dir, { recursive: true });
const faces = [
  ["telop", "Barlow Condensed", "Barlow+Condensed:wght@500;700"], ["display", "League Gothic", "League+Gothic"], ["mono", "Share Tech Mono", "Share+Tech+Mono"],
  ["geist", "Geist", "Geist:wght@400..700"], ["geist-mono", "Geist Mono", "Geist+Mono:wght@400..700"],
];
// Google only offers woff2 to what looks like a whole browser.
const headers = { "user-agent": "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/140.0.0.0 Safari/537.36" };
let css = "/* Written by fetch-fonts.mjs. */\n";
for (const [key, name, query] of faces) {
  const sheet = await (await fetch(`https://fonts.googleapis.com/css2?family=${query}&display=swap`, { headers })).text();
  for (const [, block] of sheet.matchAll(/\/\* latin \*\/\s*(@font-face \{[^}]*\})/g)) {
    const weight = block.match(/font-weight: ([^;]+);/)[1];
    const file = `${key}-${weight.replace(" ", "-")}.woff2`;
    const data = Buffer.from(await (await fetch(block.match(/url\(([^)]+)\)/)[1])).arrayBuffer());
    if (data.subarray(0, 4).toString() !== "wOF2") throw new Error(`${file} is not a woff2 file`);
    fs.writeFileSync(new URL(file, dir), data);
    css += `@font-face { font-family: "${name}"; font-weight: ${weight}; font-display: swap; src: url("./${file}") format("woff2"); }\n`;
  }
}
// EVA-UI's serif, wide and typewriter faces are only used by pieces this page doesn't have.
css += `:root {\n${faces.map(([k, n]) => `  --eva-${k}: "${n}";`).join("\n")}\n  --eva-mincho: Georgia;\n  --eva-serif: Georgia;\n  --eva-wide: "Barlow Condensed";\n  --eva-type: "Courier New";\n}\n`;
fs.writeFileSync(new URL("fonts.css", dir), css);
