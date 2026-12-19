import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';

import { pageLineage, sourceFilename, sourceOriginalUrl } from '../src/lib/page-lineage.ts';

test('page lineage reads portable Source references from OKF frontmatter', () => {
  const lineage = pageLineage(`---
type: Note
title: Durable knowledge
sources:
  - .cowiki/sources/interview.md
  - "sources/research/paper.md"
  - ../outside.md
---

# Durable knowledge
`);

  assert.deepEqual(lineage.sources, [
    '.cowiki/sources/interview.md',
    '.cowiki/sources/research/paper.md',
  ]);
  assert.equal(sourceFilename(lineage.sources[1]), 'research/paper.md');
});

test('page lineage accepts a single Source and combines Git provenance', () => {
  const lineage = pageLineage(
    `---
type: Note
sources: source.md
---
`,
    {
      commit: {
        oid: '0123456789abcdef',
        summary: 'Compile the interview',
        author: 'wfnuser',
        committedAt: 1_725_000_000,
      },
      agents: [{ name: 'Codex', changeId: 'change-1', task: 'Organize interview' }],
      review: { id: 'review-id', number: 12, title: 'Compile interview' },
    },
  );

  assert.deepEqual(lineage.sources, ['.cowiki/sources/source.md']);
  assert.equal(lineage.commit?.oid, '0123456789abcdef');
  assert.equal(lineage.agents[0]?.name, 'Codex');
  assert.equal(lineage.review?.number, 12);
});

test('page lineage ignores unsafe paths and malformed frontmatter', () => {
  assert.deepEqual(pageLineage('---\nsources: [/wiki/page.md, https://example.com]\n---\n').sources, []);
  assert.deepEqual(pageLineage('# Plain Markdown').sources, []);
});

test('Source provenance exposes only safe original web URLs', () => {
  assert.equal(
    sourceOriginalUrl('---\nsource_url: "https://example.com/article"\n---\n'),
    'https://example.com/article',
  );
  assert.equal(sourceOriginalUrl('---\nsource_url: javascript:alert(1)\n---\n'), null);
  assert.equal(sourceOriginalUrl('---\nsource_url: https://user:secret@example.com\n---\n'), null);
});

test('page lineage keeps both Sources after the Rust Agent edit trust reset', () => {
  const page = readFileSync(new URL('../../crates/cowiki-knowledge/tests/fixtures/agent-sources.md', import.meta.url), 'utf8');
  assert.deepEqual(pageLineage(page).sources, [
    '.cowiki/sources/policy.md',
    '.cowiki/sources/research/notes, 2026.md',
  ]);
});

test('scalar paths can contain commas and legacy lists still resolve', () => {
  assert.deepEqual(pageLineage('---\nsources: "notes, 2026.md"\n---\n').sources, ['.cowiki/sources/notes, 2026.md']);
  assert.deepEqual(pageLineage('---\nsources: one.md, two.md\n---\n').sources, [
    '.cowiki/sources/one.md',
    '.cowiki/sources/two.md',
  ]);
  assert.deepEqual(pageLineage('---\nsources: "one.md, https://example.org/a"\n---\n').sources, [
    '.cowiki/sources/one.md',
  ]);
  assert.deepEqual(pageLineage('---\nsources: "../escape.md, safe.md"\n---\n').sources, [
    '.cowiki/sources/safe.md',
  ]);
});

test('unrelated duplicate frontmatter keys do not hide valid Sources', () => {
  const page = `---
tags: [one]
tags: [two]
sources:
- .cowiki/sources/policy.md
---
`;
  assert.deepEqual(pageLineage(page).sources, ['.cowiki/sources/policy.md']);
});

test('only top-level YAML Source paths are resolved, with comments and quotes preserved correctly', () => {
  const page = `---
sources: ["docs/a, b.md", "sources/规则.md", .cowiki/sources/规则.md] # two unique files
nested:
  sources: [unrelated.md]
---
`;
  assert.deepEqual(pageLineage(page.replaceAll('\n', '\r\n')).sources, [
    '.cowiki/sources/docs/a, b.md',
    '.cowiki/sources/规则.md',
  ]);
  assert.deepEqual(pageLineage('---\nsources: [broken.md\n---\n').sources, []);
  assert.deepEqual(pageLineage(String.raw`---
sources:
- ..\private.md
- C:/outside.md
- /absolute.md
- .cowiki/sources/.hidden/a.md
- .cowiki/sources/../escape.md
- https://example.org/other.md
- { path: nested.md }
- safe.md # only this one
---
`).sources, ['.cowiki/sources/safe.md']);
});
