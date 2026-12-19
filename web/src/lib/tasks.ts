/**
 * Wiki-native tasks. A task is a Markdown list item that already lives in a
 * page (journal, project page, meeting note). Views only read and rewrite that
 * one line, so every view shows the same record and there is no second copy.
 *
 * Supported syntaxes:
 * - Markdown/Obsidian checkboxes: `- [ ]`, `- [x]`, `- [/]` (doing), `- [-]` (cancelled)
 * - Obsidian Tasks metadata: 📅 due, ⏳ scheduled, 🛫 start, ✅ done, ❌ cancelled,
 *   priorities 🔺 ⏫ 🔼 🔽 ⏬
 * - Dataview inline fields: `[due:: 2026-11-01]`, `(scheduled:: …)`
 * - Logseq markers: `- TODO`, `- DOING`, `- NOW`, `- LATER`, `- DONE`, `- CANCELED`
 */

export type TaskStatus = 'todo' | 'doing' | 'done' | 'cancelled';
export type TaskPriority = 'highest' | 'high' | 'medium' | 'low' | 'lowest';
export type TaskSyntax = 'checkbox' | 'logseq';

export interface TaskItem {
  /** Repo-relative path of the page that owns the task. */
  path: string;
  /** Zero-based line number in the file at the time it was read. */
  line: number;
  /** Exact original line, used to detect concurrent edits before rewriting. */
  raw: string;
  /** Display text without list markers and metadata. */
  text: string;
  status: TaskStatus;
  syntax: TaskSyntax;
  due: string | null;
  scheduled: string | null;
  start: string | null;
  doneDate: string | null;
  priority: TaskPriority | null;
  tags: string[];
  taskId: string | null;
  assignee: string | null;
  assignedBy: string | null;
  issueUrl: string | null;
  /** Day of the journal entry that contains the task, if any. */
  journalDate: string | null;
}

const CHECKBOX = /^(\s*(?:[-*+]|\d+[.)])\s+)\[([ xX/-])\]\s?(.*)$/;
const LOGSEQ = /^(\s*[-*+]\s+)(TODO|DOING|NOW|LATER|DONE|CANCELED|CANCELLED)\s+(.*)$/;
const DATE = '(\\d{4}-\\d{2}-\\d{2})';
const EMOJI_FIELDS: Array<[keyof Pick<TaskItem, 'due' | 'scheduled' | 'start' | 'doneDate'>, string]> = [
  ['due', '📅'],
  ['scheduled', '⏳'],
  ['start', '🛫'],
  ['doneDate', '✅'],
];
const PRIORITIES: Array<[TaskPriority, string]> = [
  ['highest', '🔺'],
  ['high', '⏫'],
  ['medium', '🔼'],
  ['low', '🔽'],
  ['lowest', '⏬'],
];
// Logseq: `[#A]` priorities, and SCHEDULED / DEADLINE on the lines below the task.
const LOGSEQ_PRIORITIES: Record<string, TaskPriority> = { A: 'high', B: 'medium', C: 'low' };
const LOGSEQ_DATE = /^\s*(SCHEDULED|DEADLINE):\s*<(\d{4}-\d{2}-\d{2})[^>]*>/;
const INLINE_FIELD = /[[(]\s*(due|scheduled|start|completion|done)\s*::\s*(\d{4}-\d{2}-\d{2})\s*[\])]/gi;
const TAG = /(^|\s)#([\p{L}\p{N}_/-]+)/gu;

export type TaskScope = 'team' | 'mine' | 'sent' | 'unassigned';

export function taskHandle(value: string | null): string | null {
  const handle = value?.trim().replace(/^@/, '').toLowerCase();
  return handle && /^[a-z0-9][a-z0-9_-]{0,38}$/.test(handle) ? handle : null;
}

export function filterTasks(items: TaskItem[], scope: TaskScope, me: string | null): TaskItem[] {
  const handle = taskHandle(me);
  switch (scope) {
    case 'mine': return items.filter(item => handle !== null && item.assignee === handle);
    case 'sent': return items.filter(item => handle !== null && item.assignedBy === handle && item.assignee !== null);
    case 'unassigned': return items.filter(item => !item.assignee);
    case 'team': return items;
  }
}

// Only standalone fields, never mentions or Markdown link labels. Skip inline
// code examples when both reading and replacing the fields.
const ASSIGNMENT = /(\x60+).*?\1|(^|[ \t])\[(assignee|assigned-by)::[ \t]*@([a-z0-9][a-z0-9_-]{0,38})\](?=[ \t]|$)/gi;
const TASK_ID = /<!-- cowiki-task:([a-f0-9]{8}-(?:[a-f0-9]{4}-){3}[a-f0-9]{12}) -->/i;
const ISSUE = /(\x60+).*?\1|\[([^[\]\r\n]+)\]\((https:\/\/github\.com\/[a-z0-9-]+\/[a-z0-9_.-]+\/issues\/[1-9]\d*)\)/gi;

function issueLink(text: string) {
  for (const match of text.matchAll(ISSUE)) {
    if (match[1] || text[match.index - 1] === '!' || text[match.index - 1] === '\\') continue;
    const [, , label, url] = match;
    const title = text.slice(0, match.index) + (/^#\d+$/.test(label) ? '' : label) + text.slice(match.index + match[0].length);
    return { title, issueUrl: url };
  }
  return { title: text, issueUrl: null };
}

function assignmentFields(source: string) {
  let assignee: string | null = null;
  let assignedBy: string | null = null;
  const body = source.replace(ASSIGNMENT, (match, code, _space, key, user) => {
    if (code) return match;
    if (key.toLowerCase() === 'assignee') assignee = taskHandle(user);
    else assignedBy = taskHandle(user);
    return '';
  });
  return { assignee, assignedBy, body, taskId: TASK_ID.exec(body)?.[1] ?? null };
}

function emojiDate(text: string, emoji: string): string | null {
  const match = new RegExp(`${emoji}\\uFE0F?\\s*${DATE}`, 'u').exec(text);
  return match ? match[1] : null;
}

function stripMetadata(text: string): string {
  let result = text;
  for (const [, emoji] of EMOJI_FIELDS) {
    result = result.replace(new RegExp(`${emoji}\\uFE0F?\\s*${DATE}`, 'gu'), '');
  }
  result = result.replace(new RegExp(`(?:➕|❌)\\uFE0F?\\s*${DATE}`, 'gu'), '');
  for (const [, emoji] of PRIORITIES) {
    result = result.replaceAll(emoji, '');
  }
  result = result.replace(/🔁️?\s*[^📅⏳🛫✅➕❌]*/gu, '');
  result = result.replace(INLINE_FIELD, '');
  return result.replace(/\s{2,}/g, ' ').trim();
}

/** Parse one line; returns null when it is not a task. */
export function parseTaskLine(line: string): Omit<TaskItem, 'path' | 'line' | 'journalDate'> | null {
  let status: TaskStatus;
  let syntax: TaskSyntax;
  let rest: string;
  const checkbox = CHECKBOX.exec(line);
  if (checkbox) {
    syntax = 'checkbox';
    rest = checkbox[3];
    switch (checkbox[2]) {
      case 'x': case 'X': status = 'done'; break;
      case '/': status = 'doing'; break;
      case '-': status = 'cancelled'; break;
      default: status = 'todo';
    }
  } else {
    const logseq = LOGSEQ.exec(line);
    if (!logseq) return null;
    syntax = 'logseq';
    rest = logseq[3];
    switch (logseq[2]) {
      case 'DONE': status = 'done'; break;
      case 'DOING': case 'NOW': status = 'doing'; break;
      case 'CANCELED': case 'CANCELLED': status = 'cancelled'; break;
      default: status = 'todo';
    }
  }
  const fields: Record<'due' | 'scheduled' | 'start' | 'doneDate', string | null> = {
    due: null, scheduled: null, start: null, doneDate: null,
  };
  for (const [field, emoji] of EMOJI_FIELDS) {
    fields[field] = emojiDate(rest, emoji);
  }
  for (const match of rest.matchAll(INLINE_FIELD)) {
    const key = match[1].toLowerCase();
    const value = match[2];
    if (key === 'due' && !fields.due) fields.due = value;
    if (key === 'scheduled' && !fields.scheduled) fields.scheduled = value;
    if (key === 'start' && !fields.start) fields.start = value;
    if ((key === 'completion' || key === 'done') && !fields.doneDate) fields.doneDate = value;
  }
  const logseqPriority = syntax === 'logseq' ? /\[#([ABC])\]/.exec(rest)?.[1] : undefined;
  const priority = PRIORITIES.find(([, emoji]) => rest.includes(emoji))?.[0]
    ?? (logseqPriority ? LOGSEQ_PRIORITIES[logseqPriority] : null);
  const { taskId, assignee, assignedBy, body } = assignmentFields(rest);
  const { title, issueUrl } = issueLink(body.replace(TASK_ID, ''));
  const tags = [...title.matchAll(TAG)].map((match) => match[2]);
  const text = stripMetadata(syntax === 'logseq' ? title.replace(/\[#[ABC]\]\s*/, '') : title)
    || (issueUrl ? '#' + issueUrl.split('/').pop() : '');
  if (!text && syntax === 'checkbox' && status === 'todo') return null;
  return {
    raw: line,
    taskId,
    assignee,
    assignedBy,
    issueUrl,
    text,
    status,
    syntax,
    due: fields.due,
    scheduled: fields.scheduled,
    start: fields.start,
    doneDate: fields.doneDate,
    priority,
    tags,
  };
}

/** Line ranges that are fenced code or the leading frontmatter block. */
function ignoredLines(lines: string[]): Set<number> {
  const ignored = new Set<number>();
  let index = 0;
  if (lines[0]?.trim() === '---') {
    ignored.add(0);
    for (index = 1; index < lines.length; index += 1) {
      ignored.add(index);
      if (lines[index].trim() === '---' || lines[index].trim() === '...') {
        index += 1;
        break;
      }
    }
  }
  let fence: string | null = null;
  for (; index < lines.length; index += 1) {
    const trimmed = lines[index].trimStart();
    const marker = /^(`{3,}|~{3,})/.exec(trimmed)?.[1];
    if (fence) {
      ignored.add(index);
      if (marker && marker[0] === fence[0] && marker.length >= fence.length) fence = null;
    } else if (marker) {
      fence = marker;
      ignored.add(index);
    }
  }
  return ignored;
}

/** Extract every task from a page's full file content. */
export function extractTasks(path: string, content: string, journalDate: string | null = null): TaskItem[] {
  const lines = content.split(/\r?\n/);
  const ignored = ignoredLines(lines);
  const tasks: TaskItem[] = [];
  lines.forEach((line, index) => {
    if (ignored.has(index)) return;
    const parsed = parseTaskLine(line);
    if (!parsed) return;
    if (parsed.syntax === 'logseq') {
      // Logseq keeps a task's dates on the following lines of the same block.
      for (let next = index + 1; next < lines.length; next += 1) {
        const date = LOGSEQ_DATE.exec(lines[next]);
        if (!date) break;
        if (date[1] === 'DEADLINE' && !parsed.due) parsed.due = date[2];
        if (date[1] === 'SCHEDULED' && !parsed.scheduled) parsed.scheduled = date[2];
      }
    }
    tasks.push({ ...parsed, path, line: index, journalDate });
  });
  return tasks;
}

/** Return the line with its completion state flipped. */
export function toggledTaskLine(line: string, today: string): string {
  const doneStamp = new RegExp(`\\s*✅\\uFE0F?\\s*${DATE}`, 'u');
  const checkbox = CHECKBOX.exec(line);
  if (checkbox) {
    // Done and cancelled tasks both show as checked, so either one reopens.
    const closed = checkbox[2] === 'x' || checkbox[2] === 'X' || checkbox[2] === '-';
    if (closed) {
      const reopened = checkbox[3].replace(doneStamp, '');
      return `${checkbox[1]}[ ] ${reopened}`.replace(/\s+$/, '');
    }
    const body = checkbox[3].replace(/\s+$/, '');
    const stamp = doneStamp.test(body) ? '' : ` ✅ ${today}`;
    return `${checkbox[1]}[x] ${body}${stamp}`;
  }
  const logseq = LOGSEQ.exec(line);
  if (logseq) {
    const closed = logseq[2] === 'DONE' || logseq[2].startsWith('CANCEL');
    // Logseq lines keep Logseq's syntax: only the keyword changes. A ✅ date is
    // Obsidian Tasks' and would show as text in Logseq (docs/syntax.md).
    if (closed) return `${logseq[1]}TODO ${logseq[3].replace(doneStamp, '')}`.replace(/\s+$/, '');
    return `${logseq[1]}DONE ${logseq[3]}`.replace(/\s+$/, '');
  }
  throw new Error('This line is no longer a task.');
}

/**
 * Apply a toggle to the page content. The task must still be at its recorded
 * line; if the page changed, the unique identical line elsewhere is used.
 * Anything else is reported instead of guessing.
 */
export function applyTaskToggle(content: string, task: Pick<TaskItem, 'line' | 'raw'>, today: string): string {
  return editTaskLine(content, task, (line) => toggledTaskLine(line, today));
}

function editTaskLine(content: string, task: Pick<TaskItem, 'line' | 'raw'>, edit: (line: string) => string): string {
  const newline = content.includes('\r\n') ? '\r\n' : '\n';
  const lines = content.split(/\r?\n/);
  let index = lines[task.line] === task.raw ? task.line : -1;
  if (index < 0) {
    const matches = lines.flatMap((line, position) => (line === task.raw ? [position] : []));
    if (matches.length !== 1) {
      throw new Error('This task changed in its page. Reload the task list and try again.');
    }
    index = matches[0];
  }
  lines[index] = edit(lines[index]);
  return lines.join(newline);
}

export type BoardStatus = 'todo' | 'doing' | 'done';

function assignLine(line: string, assignee: string | null, actor: string | null): string {
  const { body, taskId } = assignmentFields(line);
  if (assignee === null) return body;
  const to = taskHandle(assignee);
  const by = taskHandle(actor);
  if (!to || !by) throw new Error('Invalid task handle.');
  const metadata = ' [assignee:: @' + to + '] [assigned-by:: @' + by + ']';
  const id = taskId ? '' : ' <!-- cowiki-task:' + crypto.randomUUID() + ' -->';
  return body.replace(/(?:[ \t]+\^[\w-]+)?[ \t]*$/, suffix => metadata + id + suffix);
}

export function applyTaskAssignment(content: string, task: TaskItem, assignee: string | null, actor: string | null): string {
  return editTaskLine(content, task, line => assignLine(line, assignee, actor));
}

/**
 * The line with its status set: Obsidian Tasks' `[/]` for in progress and a
 * `✅ YYYY-MM-DD` stamp when done; Logseq lines change only their TODO / DOING /
 * DONE keyword.
 */
export function taskLineWithStatus(line: string, status: BoardStatus, today: string): string {
  const doneStamp = new RegExp(`\\s*✅\\uFE0F?\\s*${DATE}`, 'u');
  const checkbox = CHECKBOX.exec(line);
  if (checkbox) {
    const body = checkbox[3].replace(/\s+$/, '');
    if (status === 'done') {
      return `${checkbox[1]}[x] ${body}${doneStamp.test(body) ? '' : ` ✅ ${today}`}`;
    }
    const open = body.replace(doneStamp, '').replace(/^~~(.*)~~$/, '$1');
    return `${checkbox[1]}[${status === 'doing' ? '/' : ' '}] ${open}`.replace(/\s+$/, '');
  }
  const logseq = LOGSEQ.exec(line);
  if (logseq) {
    const body = logseq[3].replace(/\s+$/, '');
    if (status === 'done') return `${logseq[1]}DONE ${body}`;
    const open = body.replace(doneStamp, '').replace(/^~~(.*)~~$/, '$1');
    return `${logseq[1]}${status === 'doing' ? 'DOING' : 'TODO'} ${open}`.replace(/\s+$/, '');
  }
  throw new Error('This line is no longer a task.');
}

export function applyTaskStatus(content: string, task: Pick<TaskItem, 'line' | 'raw'>, status: BoardStatus, today: string): string {
  return editTaskLine(content, task, (line) => taskLineWithStatus(line, status, today));
}

/**
 * Completion day for a finished task: its ✅ date, else for a Logseq task
 * (which records none) its own day: scheduled, due, start or journal day.
 */
export function effectiveDoneDate(task: TaskItem): string | null {
  return task.doneDate ?? (task.syntax === 'logseq' ? taskDay(task) : null);
}

export interface WeekBoard {
  /** Monday and Sunday of the week (`YYYY-MM-DD`). */
  first: string;
  last: string;
  /** Open tasks for this week, including ones still overdue from before. */
  todo: TaskItem[];
  doing: TaskItem[];
  /** Finished during the week. */
  done: TaskItem[];
}

const byDay = (left: TaskItem, right: TaskItem) => (taskDay(left) ?? '9999').localeCompare(taskDay(right) ?? '9999');

/** Tasks for one week as board columns. Doing tasks without a date always show. */
export function weekBoard(tasks: TaskItem[], first: string, last: string): WeekBoard {
  const due = (task: TaskItem) => {
    const day = taskDay(task);
    return day !== null && day <= last;
  };
  return {
    first,
    last,
    todo: tasks.filter((task) => task.status === 'todo' && due(task)).sort(byDay),
    doing: tasks.filter((task) => task.status === 'doing' && (taskDay(task) === null || due(task))).sort(byDay),
    done: tasks
      .filter((task) => {
        const doneDay = effectiveDoneDate(task);
        return task.status === 'done' && doneDay !== null && doneDay >= first && doneDay <= last;
      })
      .sort((left, right) => (effectiveDoneDate(left) ?? '').localeCompare(effectiveDoneDate(right) ?? '')),
  };
}

/** Markdown for a new task, using Obsidian Tasks' due-date marker. */
export function newTaskLine(text: string, due: string | null = null, assignee: string | null = null, actor: string | null = null): string {
  const clean = text.replace(/\s+/g, ' ').trim();
  if (!clean) throw new Error('Task text is empty.');
  const line = `- [ ] ${clean}${due ? ` 📅 ${due}` : ''}`;
  return assignee === null ? line : assignLine(line, assignee, actor);
}

/**
 * Insert a task line into a page: under the first `## Plan` / `## Tasks` /
 * `## Todo` heading when present (after its last list item), otherwise at the
 * end of the page.
 */
export function insertTaskLine(content: string, taskLine: string): string {
  const newline = content.includes('\r\n') ? '\r\n' : '\n';
  const lines = content.split(/\r?\n/);
  const headingIndex = lines.findIndex((line) => /^#{2,3}\s+(plan|tasks?|todo|to-do|计划|任务|待办)\s*$/i.test(line.trim()));
  if (headingIndex >= 0) {
    let insertAt = headingIndex + 1;
    let index = headingIndex + 1;
    while (index < lines.length && !/^#{1,6}\s/.test(lines[index])) {
      if (lines[index].trim()) insertAt = index + 1;
      index += 1;
    }
    if (insertAt === headingIndex + 1) {
      lines.splice(insertAt, 0, '', taskLine);
    } else {
      lines.splice(insertAt, 0, taskLine);
    }
    return lines.join(newline);
  }
  const trimmed = content.replace(/\s+$/, '');
  return `${trimmed}${trimmed ? `${newline}${newline}` : ''}${taskLine}${newline}`;
}

/** The day a task is "for": its due, scheduled or start date, else its journal day. */
export function taskDay(task: TaskItem): string | null {
  return task.scheduled ?? task.due ?? task.start ?? task.journalDate;
}

export interface TaskGroups {
  overdue: TaskItem[];
  today: TaskItem[];
  upcoming: TaskItem[];
  someday: TaskItem[];
  done: TaskItem[];
}

const PRIORITY_RANK: Record<TaskPriority, number> = { highest: 0, high: 1, medium: 2, low: 3, lowest: 4 };

function compareTasks(left: TaskItem, right: TaskItem): number {
  const leftDay = taskDay(left) ?? '9999-99-99';
  const rightDay = taskDay(right) ?? '9999-99-99';
  if (leftDay !== rightDay) return leftDay < rightDay ? -1 : 1;
  const leftPriority = left.priority ? PRIORITY_RANK[left.priority] : 2;
  const rightPriority = right.priority ? PRIORITY_RANK[right.priority] : 2;
  if (leftPriority !== rightPriority) return leftPriority - rightPriority;
  if (left.path !== right.path) return left.path.localeCompare(right.path);
  return left.line - right.line;
}

/**
 * Group open tasks by day relative to `today`. A task whose due date passed is
 * overdue; a journal task without dates belongs to its journal day, so an
 * unfinished item from yesterday's plan shows up as overdue today.
 */
export function groupTasks(tasks: TaskItem[], today: string, doneLimit = 50): TaskGroups {
  const groups: TaskGroups = { overdue: [], today: [], upcoming: [], someday: [], done: [] };
  for (const task of tasks) {
    if (task.status === 'done' || task.status === 'cancelled') {
      groups.done.push(task);
      continue;
    }
    if (task.due && task.due < today) {
      groups.overdue.push(task);
      continue;
    }
    const day = taskDay(task);
    if (!day) groups.someday.push(task);
    else if (day < today) groups.overdue.push(task);
    else if (day === today) groups.today.push(task);
    else groups.upcoming.push(task);
  }
  groups.overdue.sort(compareTasks);
  groups.today.sort(compareTasks);
  groups.upcoming.sort(compareTasks);
  groups.someday.sort(compareTasks);
  groups.done.sort((left, right) => {
    const leftDay = left.doneDate ?? taskDay(left) ?? '';
    const rightDay = right.doneDate ?? taskDay(right) ?? '';
    return leftDay === rightDay ? compareTasks(left, right) : (leftDay < rightDay ? 1 : -1);
  });
  groups.done = groups.done.slice(0, doneLimit);
  return groups;
}

/** The Tasks view's tabs; each can be read as a list or a board. */
export type TaskTab = 'today' | 'week' | 'upcoming' | 'someday' | 'done';

/**
 * A list tab as board columns: the tab's open tasks split into To do and
 * Doing, and Done for what was finished today among that tab's tasks
 * (This week uses `weekBoard`, whose Done is the whole week).
 */
export function tabBoard(
  tasks: TaskItem[],
  groups: TaskGroups,
  tab: 'today' | 'upcoming' | 'someday',
  today: string,
): Pick<WeekBoard, 'todo' | 'doing' | 'done'> {
  const open = tab === 'today' ? [...groups.overdue, ...groups.today] : groups[tab];
  const inTab = (task: TaskItem) => {
    if (tab === 'today') return true;
    const day = taskDay(task);
    return tab === 'upcoming' ? day !== null && day > today : day === null;
  };
  return {
    todo: open.filter((task) => task.status !== 'doing'),
    doing: open.filter((task) => task.status === 'doing'),
    done: tasks
      .filter((task) => task.status === 'done' && effectiveDoneDate(task) === today && inTab(task))
      .sort(compareTasks),
  };
}

/** A pasted copy can share a portable ID. Always disambiguate the UI row. */
export function taskKey(task: Pick<TaskItem, 'path' | 'line' | 'raw' | 'taskId'>): string {
  return JSON.stringify([task.path, task.line, task.taskId ?? task.raw]);
}
