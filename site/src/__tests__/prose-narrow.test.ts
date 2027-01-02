import { describe, expect, it } from 'vitest';
import { readFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';

const css = readFileSync(fileURLToPath(new URL('../styles/site.css', import.meta.url)), 'utf8');

// The one block of rules for windows narrower than 640 px.
function narrowRules(): string {
  const start = css.indexOf('@media (max-width: 640px) {');
  expect(start).toBeGreaterThan(-1);
  return css.slice(start, css.indexOf('\n}\n', start));
}

describe('a page of text at 320 px', () => {
  it('breaks a path that has no space in it', () => {
    expect(narrowRules()).toMatch(/\.prose code \{\s*overflow-wrap: anywhere;/);
  });

  it('spends no width after the last column of a table', () => {
    expect(narrowRules()).toMatch(/\.prose td:last-child \{\s*padding-right: 0;/);
  });
});
