import { describe, it, expect, beforeAll } from 'vitest';
import { existsSync, readdirSync, readFileSync, statSync } from 'node:fs';
import { join, relative } from 'node:path';
import { fileURLToPath } from 'node:url';
import { ELEMENT_NODE, parse, walkSync, type ElementNode, type Node } from 'ultrahtml';

const ROOT = fileURLToPath(new URL('..', import.meta.url));
const DIST = join(ROOT, 'dist');

function pages(dir: string): string[] {
  return readdirSync(dir).flatMap((entry) => {
    const full = join(dir, entry);
    if (statSync(full).isDirectory()) return entry === 'demo' ? [] : pages(full);
    return entry.endsWith('.html') ? [full] : [];
  });
}

const isKeycap = (node: Node | undefined): node is ElementNode =>
  node?.type === ELEMENT_NODE && node.name === 'kbd' && /(^|\s)kc(\s|$)/.test(node.attributes.class ?? '');

const textOf = (node: Node): string => ('children' in node ? node.children.map(textOf).join('') : node.value);

const isChord = (node: Node): node is ElementNode =>
  node.type === ELEMENT_NODE && node.name === 'span' && /(^|\s)chord(\s|$)/.test(node.attributes.class ?? '');

beforeAll(() => {
  expect(existsSync(DIST), 'dist/ is missing. This suite runs after `pnpm build`.').toBe(true);
});

describe('keycaps as built', () => {
  it('hold every chord of two or more keys in one span.chord, so it never breaks between keys', () => {
    const loose: string[] = [];
    for (const file of pages(DIST)) {
      walkSync(parse(readFileSync(file, 'utf8')), (node) => {
        if (node.type !== ELEMENT_NODE) return;
        const children: Node[] = node.children;
        children.forEach((child, i) => {
          if (!isKeycap(child) || !isKeycap(children[i + 1])) return;
          if (!isChord(node)) loose.push(`${relative(DIST, file)}: ${textOf(child)}`);
        });
      });
    }
    expect(loose).toEqual([]);
  });

  it('name every chord in words, since a screen reader has no words for the glyphs', () => {
    const names: string[] = [];
    const unnamed: string[] = [];
    for (const file of pages(DIST)) {
      walkSync(parse(readFileSync(file, 'utf8')), (node) => {
        if (!isChord(node)) return;
        const name = node.attributes['aria-label'] ?? '';
        if (node.attributes.role === 'img' && /^[A-Za-z0-9]+( [A-Za-z0-9]+)*$/.test(name)) names.push(name);
        else unnamed.push(`${relative(DIST, file)}: ${textOf(node)}`);
      });
    }
    expect(unnamed).toEqual([]);
    expect(names).toEqual(expect.arrayContaining(['Command Shift Space', 'Control Shift Space']));
  });
});
