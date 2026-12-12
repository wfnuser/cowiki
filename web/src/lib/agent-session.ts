// The native Agent session contract (mirrors web/src-tauri/src/agent_runtime/
// contract.rs). Pure functions only: no Tauri calls, so it runs under node.
import type { AgentKind } from './agents.ts';
import type { TranslationKey } from './i18n.ts';

export type AgentStatus =
  | 'starting'
  | 'idle'
  | 'running'
  | 'waiting'
  | 'stopping'
  | 'stopped'
  | 'failed'
  | 'interrupted';
export type AgentMode = 'live' | 'background';
export type ToolStatus = 'running' | 'completed' | 'failed' | 'declined' | 'stopped';
export type ToolKind = 'command' | 'file' | 'search' | 'mcp' | 'think' | 'other';

export type AgentMessageItem = {
  type: 'message';
  id: string;
  role: 'user' | 'assistant';
  text: string;
  turnId: string | null;
};
export type AgentToolItem = {
  type: 'tool';
  id: string;
  turnId: string | null;
  name: string;
  toolKind: ToolKind;
  status: ToolStatus;
  output: string;
  truncated: boolean;
};
export type AgentItem = AgentMessageItem | AgentToolItem;

export type AgentApproval = {
  id: string;
  turnId: string | null;
  kind: 'command' | 'file' | 'tool';
  title: string;
  description: string;
  command: string | null;
  cwd: string | null;
  paths: string[];
};

export type AgentSnapshot = {
  sessionId: string;
  provider: AgentKind;
  title: string;
  spaceSlug: string;
  mode: AgentMode;
  changeId: string | null;
  threadId: string | null;
  /** The model the Agent reports it is using. */
  model: string | null;
  /** The model the person picked from the Agent's list; null = its default. */
  requestedModel?: string | null;
  seq: number;
  status: AgentStatus;
  items: AgentItem[];
  approvals: AgentApproval[];
  error: string | null;
  notice: string | null;
  closed: boolean;
  createdAt: number;
  updatedAt: number;
};

export type AgentEvent = { sessionId: string; seq: number; snapshot: AgentSnapshot };

export type NativeStatus =
  | 'available'
  | 'signedOut'
  | 'notInstalled'
  | 'incompatible'
  | 'broken'
  | 'unsupported';

export type NativeReadiness = {
  agent: AgentKind;
  status: NativeStatus;
  protocol: string | null;
  version: string | null;
  account: string | null;
  message: string | null;
  detail: string | null;
  canSignIn: boolean;
  /** Models the Agent listed itself; CoWiki never adds any. */
  models?: ModelOption[];
};

export type ModelOption = {
  id: string;
  name: string;
  description: string | null;
  isDefault: boolean;
  /** The concrete model an alias runs (Claude's `opus`). */
  resolved: string | null;
};

/** The name to show for a session's model: the pick, else what the Agent
 * reports, else its default. */
export function modelLabel(models: readonly ModelOption[], chosen: string | null | undefined, reported?: string | null): string | null {
  // An alias ("default", "opus") reads as the model it runs when one is listed.
  const named = (option: ModelOption) => {
    if (!option.resolved) return option.name;
    const concrete = models.find((other) => other !== option && !other.isDefault
      && (other.id === option.resolved || other.resolved === option.resolved));
    return option.isDefault && concrete ? concrete.name : option.name;
  };
  const exact = (id: string) => models.find((model) => model.id === id);
  const runs = (id: string) => models.find((model) => !model.isDefault && model.resolved === id)
    ?? models.find((model) => model.resolved === id);
  if (chosen) {
    const option = exact(chosen);
    return option ? named(option) : chosen;
  }
  if (reported) {
    const option = exact(reported) ?? runs(reported);
    return option ? named(option) : reported;
  }
  const fallback = models.find((model) => model.isDefault);
  return fallback ? named(fallback) : null;
}

export type SessionGroup = { label: string; sessions: AgentSnapshot[] };

/** A translator like `useI18n().t`; callers without one get the English key. */
type Translate = (key: TranslationKey, vars?: Record<string, string | number>) => string;

const englishTranslate: Translate = (key, vars) => (
  vars
    ? key.replace(/\{(\w+)\}/g, (match, name: string) => (
      Object.prototype.hasOwnProperty.call(vars, name) ? String(vars[name]) : match
    ))
    : key
);

/** Sessions by last activity: Today, Yesterday, Previous 7 days, Older. */
export function sessionGroups(
  sessions: readonly AgentSnapshot[],
  now = Date.now(),
  t: Translate = englishTranslate,
): SessionGroup[] {
  const day = new Date(now);
  day.setHours(0, 0, 0, 0);
  const today = day.getTime();
  const bounds: Array<[string, number]> = [
    [t('Today'), today],
    [t('Yesterday'), today - 86_400_000],
    [t('Previous 7 days'), today - 7 * 86_400_000],
    [t('Older'), Number.NEGATIVE_INFINITY],
  ];
  const groups = bounds.map(([label]) => ({ label, sessions: [] as AgentSnapshot[] }));
  for (const session of [...sessions].sort((a, b) => b.updatedAt - a.updatedAt)) {
    const index = bounds.findIndex(([, start]) => session.updatedAt >= start);
    groups[index]!.sessions.push(session);
  }
  return groups.filter((group) => group.sessions.length > 0);
}

/** "now", "5m", "3h", "Tue", "12 Nov": short, for a list column. */
export function shortAgo(at: number, now = Date.now(), locales?: string): string {
  const minutes = Math.floor((now - at) / 60_000);
  const hours = Math.floor(minutes / 60);
  // English keeps its compact "5m" / "2h"; other languages say it their way ("5分钟前").
  const english = !locales || locales.startsWith('en');
  const relative = english ? null : new Intl.RelativeTimeFormat(locales, { numeric: 'auto', style: 'short' });
  if (minutes < 1) return relative ? relative.format(0, 'second') : 'now';
  if (minutes < 60) return relative ? relative.format(-minutes, 'minute') : `${minutes}m`;
  if (hours < 24) return relative ? relative.format(-hours, 'hour') : `${hours}h`;
  const date = new Date(at);
  if (now - at < 7 * 86_400_000) return date.toLocaleDateString(locales, { weekday: 'short' });
  return date.toLocaleDateString(locales, { day: 'numeric', month: 'short' });
}

export type LoginEvent = { agent: AgentKind; status: 'completed' | 'failed' | 'cancelled'; message: string | null };

const BUSY: ReadonlySet<AgentStatus> = new Set(['starting', 'running', 'waiting', 'stopping']);

export function isBusy(status: AgentStatus): boolean {
  return BUSY.has(status);
}

/** A valid event for this session with a newer sequence wins; anything else
 * (another session, a duplicate, an older or malformed snapshot) is ignored. */
export function acceptSnapshot(current: AgentSnapshot | null, event: AgentEvent): AgentSnapshot | null {
  const { snapshot } = event;
  if (!snapshot || snapshot.sessionId !== event.sessionId || snapshot.seq !== event.seq) return current;
  if (current && current.sessionId !== event.sessionId) return current;
  if (current && snapshot.seq <= current.seq) return current;
  return snapshot;
}

export type SessionMap = ReadonlyMap<string, AgentSnapshot>;

/** Applies an event to the sessions of one Space; other Spaces never enter. */
export function applyEvent(sessions: SessionMap, spaceSlug: string, event: AgentEvent): SessionMap {
  if (!event?.snapshot || event.snapshot.spaceSlug !== spaceSlug) return sessions;
  const current = sessions.get(event.sessionId) ?? null;
  const next = acceptSnapshot(current, event);
  if (next === current || next === null) return sessions;
  const copy = new Map(sessions);
  copy.set(event.sessionId, next);
  return copy;
}

/** Merges a listed snapshot (from `agent_list_sessions`) without going back
 * in time if a newer event already arrived. */
export function mergeListed(sessions: SessionMap, spaceSlug: string, listed: AgentSnapshot[]): SessionMap {
  let result = sessions;
  for (const snapshot of listed) {
    result = applyEvent(result, spaceSlug, { sessionId: snapshot.sessionId, seq: snapshot.seq, snapshot });
  }
  return result;
}

export function orderedSessions(sessions: SessionMap): AgentSnapshot[] {
  return [...sessions.values()].sort((left, right) => right.updatedAt - left.updatedAt);
}

export function statusLabel(
  snapshot: Pick<AgentSnapshot, 'status' | 'closed'>,
  t: Translate = englishTranslate,
): string {
  if (snapshot.closed) return t('Closed');
  switch (snapshot.status) {
    case 'starting': return t('Starting');
    case 'idle': return t('Ready');
    case 'running': return t('Working');
    case 'waiting': return t('Needs approval');
    case 'stopping': return t('Stopping');
    case 'stopped': return t('Stopped');
    case 'failed': return t('Failed');
    case 'interrupted': return t('Interrupted');
  }
}

export function canSend(snapshot: AgentSnapshot): boolean {
  return !snapshot.closed && !isBusy(snapshot.status);
}

export function canResume(snapshot: AgentSnapshot): boolean {
  return !snapshot.closed && snapshot.status === 'interrupted' && Boolean(snapshot.threadId);
}

/** Tool steps that belong together are shown under one disclosure; the last
 * running step stays visible. */
export function summarizeTool(item: AgentToolItem): string {
  switch (item.status) {
    case 'running': return 'Running';
    case 'completed': return 'Done';
    case 'failed': return 'Failed';
    case 'declined': return 'Declined';
    case 'stopped': return 'Stopped';
  }
}

/** A transcript entry as the sidebar draws it: a message, or a run of
 * consecutive tool steps folded into one line. */
export type TranscriptBlock =
  | { type: 'message'; item: AgentMessageItem }
  | { type: 'work'; id: string; steps: AgentToolItem[] };

export function transcriptBlocks(items: readonly AgentItem[]): TranscriptBlock[] {
  const blocks: TranscriptBlock[] = [];
  for (const item of items) {
    if (item.type === 'message') {
      blocks.push({ type: 'message', item });
      continue;
    }
    const last = blocks.at(-1);
    if (last?.type === 'work') last.steps.push(item);
    else blocks.push({ type: 'work', id: `work-${item.id}`, steps: [item] });
  }
  return blocks;
}

const STEP_KEYS: Record<Exclude<ToolKind, 'think'>, [TranslationKey, TranslationKey]> = {
  command: ['{count} command', '{count} commands'],
  file: ['{count} edit', '{count} edits'],
  search: ['{count} lookup', '{count} lookups'],
  mcp: ['{count} tool call', '{count} tool calls'],
  other: ['{count} step', '{count} steps'],
};

/** One quiet line for a run of steps: "2 commands · 1 tool call". */
export function workSummary(
  steps: readonly AgentToolItem[],
  t: Translate = englishTranslate,
): { text: string; failed: number; declined: number } {
  const counts = new Map<Exclude<ToolKind, 'think'>, number>();
  let thoughts = 0;
  for (const step of steps) {
    if (step.toolKind === 'think') thoughts += 1;
    else counts.set(step.toolKind, (counts.get(step.toolKind) ?? 0) + 1);
  }
  const parts = [...counts.entries()].map(([kind, count]) => (
    t(STEP_KEYS[kind][count === 1 ? 0 : 1], { count })
  ));
  if (parts.length === 0) parts.push(thoughts > 1 ? t('Thought {count} times', { count: thoughts }) : t('Thought'));
  return {
    text: parts.join(' · '),
    failed: steps.filter((step) => step.status === 'failed').length,
    declined: steps.filter((step) => step.status === 'declined').length,
  };
}

/** "2.1.296 (Claude Code)" or "codex-cli 0.166.0" → "2.1.296" / "0.166.0". */
export function shortVersion(version: string | null): string | null {
  return version?.match(/\d+\.\d+\.\d+/)?.[0] ?? null;
}
