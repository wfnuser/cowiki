import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';

const mainLayout = readFileSync(new URL('../src/pages/MainLayout.tsx', import.meta.url), 'utf8');
const contentHeader = readFileSync(
  new URL('../src/components/layout/ContentHeader.tsx', import.meta.url),
  'utf8',
);
const design = readFileSync(new URL('../src/lib/design.ts', import.meta.url), 'utf8');
const agentPanel = readFileSync(
  new URL('../src/components/agent/AgentPanel.tsx', import.meta.url),
  'utf8',
);
const spacePanel = readFileSync(
  new URL('../src/components/layout/SpacePanel.tsx', import.meta.url),
  'utf8',
);
const statusMenu = readFileSync(
  new URL('../src/components/layout/SpaceStatusMenu.tsx', import.meta.url),
  'utf8',
);

test('the page header has no unused overflow actions menu', () => {
  assert.equal(mainLayout.includes('aria-label="More actions"'), false);
});

test('the page, Space, and Agent panel headers share one visual baseline', () => {
  assert.match(design, /export const APP_HEADER_HEIGHT = 48/);
  assert.match(
    contentHeader,
    /height: APP_HEADER_HEIGHT,\s+minHeight: APP_HEADER_HEIGHT/,
  );
  assert.match(
    agentPanel,
    /height: APP_HEADER_HEIGHT, minHeight: APP_HEADER_HEIGHT/,
  );
  assert.match(
    spacePanel,
    /height: APP_HEADER_HEIGHT, minHeight: APP_HEADER_HEIGHT/,
  );
});

test('the Agent panel header keeps its controls on one centered line', () => {
  assert.match(
    agentPanel,
    /className="flex shrink-0 items-center gap-1 border-b/,
  );
  assert.equal(agentPanel.includes('className="mb-1.5 shrink-0'), false);
  assert.equal(agentPanel.includes('className="mb-1.5 ml-1'), false);
});

test('long breadcrumbs cannot shrink or wrap the header actions', () => {
  assert.match(contentHeader, /className="app-breadcrumb"/);
  assert.match(contentHeader, /className="app-header-actions"/);
});

test('source ingestion uses a direct accessible plus action beside Sources', () => {
  const headerActions = mainLayout
    .split('{/* Right: actions */}')[1]
    .split('{/* User menu moved to Rail bottom avatar */}')[0];
  const sourcesSection = spacePanel
    .split('{/* Section 1: Sources */}')[1]
    .split('{/* OKF concepts form one arbitrary bundle-relative hierarchy. */}')[0];
  assert.doesNotMatch(headerActions, /Add Source/);
  assert.match(sourcesSection, /aria-label=(?:"Add Source"|\{t\('Add Source'\)\})/);
  assert.match(sourcesSection, /title=(?:"Add Source"|\{t\('Add Source'\)\})/);
  assert.match(sourcesSection, /onClick=\{onShowIngest\}/);
  assert.match(sourcesSection, /<Plus size=\{13\}/);
  assert.doesNotMatch(sourcesSection, /DropdownMenu|MoreHorizontal/);
});

test('Source titles use a dedicated overflow-safe presentation class', () => {
  assert.match(mainLayout, /className="page-title page-title--compact source-title"/);
});

test('the desktop header merges version and Cloud state into one quiet menu', () => {
  assert.match(mainLayout, /desktop && activeWorkspace\?\.localPath/);
  assert.match(mainLayout, /change\.status === 'open'/);
  assert.match(mainLayout, /<SpaceStatusMenu/);
  assert.doesNotMatch(mainLayout, /WorkspaceContextBadge|VersionSwitcher/);
  // Sentence case inside the menu; the words live there, not in the bar.
  assert.match(statusMenu, />\s*(?:\{t\(')?Version(?:'\)\})?\s*</);
  assert.match(statusMenu, /See all in Reviews/);
  assert.doesNotMatch(statusMenu, /WORKING|UPSTREAM|AGENT CHANGES|CHECKPOINTS|Discarded|Merged/);
  assert.match(statusMenu, /<ChevronDown[^>]*aria-hidden[^>]*\/>/);
});

test('the status trigger shows a dot only when changes need attention', () => {
  // User decision 2026-11-23: no status words in the bar, a dot for unsent changes.
  assert.match(statusMenu, /\{context\.attention && \(\s*<span data-testid="space-status-dot"/);
});

test('the header has no Edit button and opens the Agent from the corner its sidebar closes from', () => {
  const headerActions = mainLayout
    .split('{/* Right: actions */}')[1]
    .split('{/* User menu moved to Rail bottom avatar */}')[0];
  assert.doesNotMatch(headerActions, />\s*Edit\s*</);
  assert.doesNotMatch(headerActions, /Pencil/);
  assert.match(headerActions, /!agentPanelOpen && \(/);
  assert.match(headerActions, /<Bot size=\{16\} \/>/);
  assert.match(agentPanel, /aria-label=\{t\('Close agent panel'\)\}[^>]*>\s*<PanelRight \/>/);
});
