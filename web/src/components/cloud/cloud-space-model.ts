import type { CloudSyncResult } from '../../local-api.ts';
import type { TranslationKey } from '../../lib/i18n.ts';

export type CloudDialogKind = 'publish' | 'submit' | 'sync-submit' | 'submitted' | 'attention';

type Translate = (key: TranslationKey, vars?: Record<string, string | number>) => string;

const englishTranslate: Translate = (key, vars) => (
  vars
    ? key.replace(/\{(\w+)\}/g, (match, name: string) => (
      Object.prototype.hasOwnProperty.call(vars, name) ? String(vars[name]) : match
    ))
    : key
);

/** Raw text from a failed Cloud operation. */
export function cloudErrorMessage(cause: unknown): string {
  if (cause instanceof Error) return cause.message;
  return cause == null ? '' : String(cause);
}

/**
 * What the dialog's error banner should show. `null` means there is no error;
 * an empty string is still a failure (a thrown `new Error('')`) and renders the
 * localized generic message rather than nothing.
 */
export function cloudErrorBanner(
  error: string | null,
  t: Translate = englishTranslate,
): { title: string; description: string } | null {
  if (error === null) return null;
  return {
    title: t('Cloud action failed'),
    description: error || t('Cloud operation failed.'),
  };
}

export interface CloudDialogModel {
  kind: CloudDialogKind;
  title: string;
  primaryLabel: string | null;
  commitMessageRequired: boolean;
  safeStop: boolean;
}

export function cloudDialogModel(
  status: CloudSyncResult,
  hasLocalChanges: boolean,
  t: Translate = englishTranslate,
): CloudDialogModel {
  if (status.state === 'unlinked') {
    return {
      kind: 'publish',
      title: t('Publish to Cloud'),
      primaryLabel: t('Publish Space'),
      commitMessageRequired: hasLocalChanges,
      safeStop: false,
    };
  }
  if (status.state === 'conflicted' || status.state === 'leaseRejected') {
    return {
      kind: 'attention',
      title: t('Cloud sync needs attention'),
      primaryLabel: null,
      commitMessageRequired: false,
      safeStop: true,
    };
  }
  if (status.state === 'submitted' && status.pullRequest) {
    return {
      kind: 'submitted',
      title: t('Pull request #{number}', { number: status.pullRequest.number }),
      primaryLabel: t('Update pull request'),
      commitMessageRequired: hasLocalChanges,
      safeStop: false,
    };
  }
  if (status.state === 'needsSync') {
    return {
      kind: 'sync-submit',
      title: t('Sync and submit'),
      primaryLabel: hasLocalChanges ? t('Commit, sync, and submit') : t('Sync and submit'),
      commitMessageRequired: hasLocalChanges,
      safeStop: false,
    };
  }
  return {
    kind: 'submit',
    title: t('Submit to Cloud'),
    primaryLabel: hasLocalChanges ? t('Commit and submit') : t('Submit current main'),
    commitMessageRequired: hasLocalChanges,
    safeStop: false,
  };
}

/** The engine reports these states in English; show them in the UI language. */
const STATUS_KEYS: Record<string, TranslationKey> = {
  'This Space is local only.': 'This Space is local only.',
  'Cloud Space linked and initialized.': 'Cloud Space linked and initialized.',
  'Local main has uncommitted files; automatic sync did not change it.': 'Local main has uncommitted files; automatic sync did not change it.',
  'Local main is up to date with Cloud main.': 'Local main is up to date with Cloud main.',
  'Local main pushed to the Cloud user branch.': 'Local main pushed to the Cloud user branch.',
  'The Cloud user branch changed on another device; fetch and review it before retrying.': 'The Cloud user branch changed on another device; fetch and review it before retrying.',
  'Conflict resolution completed and local main is rebased.': 'Conflict resolution completed and local main is rebased.',
  'Local main has uncommitted files.': 'Local main has uncommitted files.',
  'Cloud main has not been fetched yet.': 'Cloud main has not been fetched yet.',
  'Local main and Cloud main differ; sync before submitting.': 'Local main and Cloud main differ; sync before submitting.',
  'Local main matches Cloud main.': 'Local main matches Cloud main.',
  'Local main rebased onto Cloud main.': 'Local main rebased onto Cloud main.',
  'Rebase stopped for manual conflict resolution.': 'Rebase stopped for manual conflict resolution.',
};

export function cloudStatusMessage(message: string, t: Translate = englishTranslate): string {
  const key = STATUS_KEYS[message];
  if (key) return t(key);
  const submitted = message.match(/^Submitted Cloud pull request #(\d+)\.$/);
  if (submitted) return t('Submitted Cloud pull request #{number}.', { number: submitted[1]! });
  return message;
}

export function cloudPullRequestUrl(status: CloudSyncResult): string | null {
  if (!status.cloudBaseUrl || !status.cloudSpaceId || !status.pullRequest) return null;
  const base = status.cloudBaseUrl.replace(/\/$/, '');
  return `${base}/cloud/spaces/${encodeURIComponent(status.cloudSpaceId)}/reviews/${encodeURIComponent(status.pullRequest.id)}`;
}

export function cloudSpaceUrl(status: CloudSyncResult): string | null {
  if (!status.cloudBaseUrl || !status.cloudSpaceId) return null;
  return `${status.cloudBaseUrl.replace(/\/$/, '')}/cloud/spaces/${encodeURIComponent(status.cloudSpaceId)}/wiki`;
}
