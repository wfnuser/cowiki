import type { IngestFileOutcome, SourceItem } from '../api.ts';
import type { TranslationKey } from './i18n.ts';

export interface FileIngestResult {
  remainingFiles: string[];
  error: string;
  shouldClose: boolean;
}

export type SourceImportKind = 'text' | 'url' | 'file';

/** A translator like `useI18n().t`; tests use the English passthrough below. */
type Translate = (key: TranslationKey, vars?: Record<string, string | number>) => string;

const englishTranslate: Translate = (key, vars) => (
  vars
    ? key.replace(/\{(\w+)\}/g, (match, name: string) => (
      Object.prototype.hasOwnProperty.call(vars, name) ? String(vars[name]) : match
    ))
    : key
);

export function sourceImportProgressLabel(
  kind: SourceImportKind,
  fileCount: number,
  t: Translate = englishTranslate,
): string {
  if (kind === 'file') {
    return fileCount === 1
      ? t('Reading and extracting one source…')
      : t('Reading and extracting {count} sources…', { count: fileCount });
  }
  return t('Saving and indexing source…');
}

export function sourceReadyLabel(agentName: string, t: Translate = englishTranslate): string {
  return t('Ready for {agent} to organize', { agent: agentName });
}

export function sourceImportStorageLabel(desktop: boolean, t: Translate = englishTranslate): string {
  return desktop
    ? t('Saved locally and added to the OKF and search indexes.')
    : t('Added to this Space and its search index.');
}

export function mergeImportedSources(
  current: SourceItem[],
  imported: SourceItem[],
): SourceItem[] {
  const sources = new Map(current.map((source) => [source.filename, source]));
  imported.forEach((source) => sources.set(source.filename, source));
  return [...sources.values()];
}

export function sourceOrganizationTask(sources: SourceItem[]): string {
  const paths = sources
    .map((source) => source.filename.startsWith('.cowiki/sources/')
      ? source.filename
      : `.cowiki/sources/${source.filename.replace(/^sources\//, '')}`)
    .map((path) => `- ${path}`)
    .join('\n');
  return [
    'Organize the newly imported OKF Source files below into durable knowledge.',
    'Read each Source, update the appropriate Concepts and indexes, and do not modify the Source files.',
    'Inspect cowiki_extraction metadata when present. Preserve extraction caveats and do not invent content missing from the original extraction.',
    'Preserve provenance in every knowledge page you create or update with portable frontmatter in this exact form:',
    'sources:',
    '  - .cowiki/sources/<source-file>.md',
    'Use only the Source paths that support that page.',
    paths,
  ].join('\n');
}

function fileName(path: string): string {
  return path.split(/[\\/]/).pop() || path;
}

export function fileIngestResult(outcomes: IngestFileOutcome[], t: Translate = englishTranslate): FileIngestResult {
  const failed = outcomes.filter((outcome) => outcome.error);
  if (failed.length === 0) {
    return { remainingFiles: [], error: '', shouldClose: true };
  }

  return {
    remainingFiles: failed.map((outcome) => outcome.sourcePath),
    error: t('{failed} of {total} files failed. {details}', {
      failed: failed.length,
      total: outcomes.length,
      details: failed.map((outcome) => `${fileName(outcome.sourcePath)} (${outcome.error})`).join(', '),
    }),
    shouldClose: false,
  };
}

/** Successful imports can still need human review; they must not enter the retry list. */
export function fileIngestWarnings(outcomes: IngestFileOutcome[], t: Translate = englishTranslate): string[] {
  return outcomes.flatMap((outcome) => {
    const report = outcome.extraction;
    if (!outcome.source || !report || report.status === 'pass' || report.status === 'fail') return [];
    const label = report.status === 'fallback' ? t('Imported with a fallback') : t('Review extraction');
    return [`${fileName(outcome.sourcePath)} — ${label}: ${report.diagnostics.join(' ')}`];
  });
}
