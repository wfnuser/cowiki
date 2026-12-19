import { isMap, isScalar, isSeq, parseDocument } from 'yaml';

export interface CommitProvenance {
  oid: string;
  summary: string;
  author: string;
  committedAt: number;
}

export interface AgentProvenance {
  name: string;
  changeId: string;
  task: string;
}

export interface ReviewProvenance {
  id: string;
  number: number;
  title: string;
}

export interface DocumentProvenance {
  commit?: CommitProvenance | null;
  agents?: AgentProvenance[] | null;
  review?: ReviewProvenance | null;
}

export interface PageLineage {
  sources: string[];
  commit: CommitProvenance | null;
  agents: AgentProvenance[];
  review: ReviewProvenance | null;
}

export function pageLineage(document: string, provenance?: DocumentProvenance | null): PageLineage {
  return {
    sources: frontmatterSources(document),
    commit: provenance?.commit ?? null,
    agents: provenance?.agents ?? [],
    review: provenance?.review ?? null,
  };
}

export function sourceFilename(path: string): string {
  return path.replace(/^\.cowiki\/sources\//, '');
}

export { sourceUrlFromDocument as sourceOriginalUrl } from './page-frontmatter.ts';

function frontmatterSources(document: string): string[] {
  const match = document.match(/^---\r?\n([\s\S]*?)\r?\n---(?:\r?\n|$)/);
  if (!match || !match[1].includes('sources')) return [];
  // serde_yaml emits indentless sequences after an Agent edit. Read literal
  // scalar nodes only, without expanding aliases or constructing nested data.
  try {
    const header = parseDocument(match[1], { logLevel: 'silent', uniqueKeys: false });
    if (header.errors.length || !isMap(header.contents)) return [];
    const sources: unknown = header.contents.get('sources', true);
    if (isScalar(sources) && typeof sources.value === 'string' && sources.value.includes(',')) {
      const whole = normalizeSourceRef(sources.value);
      const parts = sources.value.split(',').map(normalizeSourceRef);
      // Match Rust okf::source_references: keep a single filename containing
      // a comma (e.g. "notes, 2026.md"), otherwise split legacy comma lists
      // (including lists that mix local Markdown paths with external URLs).
      if (whole && !parts.every((path) => path !== null)) return [whole];
      return [...new Set(parts.filter((path): path is string => path !== null))];
    }
    const paths = new Set<string>();
    for (const item of isSeq(sources) ? sources.items : [sources]) {
      if (!isScalar(item) || typeof item.value !== 'string') continue;
      const path = normalizeSourceRef(item.value);
      if (path) paths.add(path);
    }
    return [...paths];
  } catch {
    // Malformed frontmatter must not prevent reading the page.
    return [];
  }
}

function normalizeSourceRef(raw: string): string | null {
  const value = raw.trim();
  if (value.includes('\\') || value.includes(':') || value.includes('\0')) return null;
  const relative = value.startsWith('.cowiki/sources/')
    ? value.slice('.cowiki/sources/'.length)
    : value.startsWith('sources/')
      ? value.slice('sources/'.length)
      : value;
  if (!relative.toLowerCase().endsWith('.md')) return null;
  const parts = relative.split('/');
  if (parts.some((part) => !part || part === '.' || part === '..' || part.startsWith('.'))) return null;
  return `.cowiki/sources/${parts.join('/')}`;
}
