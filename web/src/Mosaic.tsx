import type { CSSProperties } from "react";
import glyphs from "./glyphs.json";

type Glyph = keyof typeof glyphs;

const NOISE = "░▒▓";

// Deterministic jitter so the build-up looks random but never changes between renders.
function jitter(n: number) {
  const x = Math.sin(n * 12.9898) * 43758.5453;
  return x - Math.floor(x);
}

export function Mosaic({ word, mark = true, tile = 8 }: { word: string; mark?: boolean; tile?: number }) {
  const parts: { glyph: Glyph; red: boolean }[] = [];
  if (mark) parts.push({ glyph: "bollard", red: true });
  for (const ch of word) if (ch in glyphs) parts.push({ glyph: ch as Glyph, red: false });

  let n = 0;
  return (
    <div className="mosaic" style={{ "--t": `${tile}px` } as CSSProperties} role="img" aria-label={word}>
      {parts.map((p, gi) => (
        <div key={gi} className={p.red ? "glyph red" : "glyph"} data-gap={p.red ? "wide" : undefined} aria-hidden="true">
          {glyphs[p.glyph].map((row, y) =>
            [...row].map((c, x) => {
              const i = n++;
              if (c !== "X") return <i key={`${x}-${y}`} className="off" />;
              return (
                <i key={`${x}-${y}`} style={{ "--d": `${Math.round(gi * 90 + jitter(i) * 520)}ms` } as CSSProperties}>
                  {NOISE[i % NOISE.length]}
                </i>
              );
            }),
          )}
        </div>
      ))}
    </div>
  );
}
