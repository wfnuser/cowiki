/** The only page capabilities handed to trusted built-ins: no overwrite/delete. */
export interface SpacePagePorts {
  read: (path: string) => Promise<string>;
  createOnly: (path: string, body: string) => Promise<void>;
  refresh: () => Promise<void>;
  open: (path: string) => Promise<void>;
}

export interface SpacePageAdapter {
  read: (path: string) => Promise<string | null>;
  createOnly: (path: string, body: string) => Promise<'created' | 'exists'>;
  refresh: () => Promise<void>;
  open: (path: string) => Promise<void>;
}

export class PluginUnavailableError extends Error {
  constructor() { super('This plugin action is no longer available in the current Space'); }
}

function errorCode(error: unknown): unknown {
  return error && typeof error === 'object' && 'code' in error ? error.code : null;
}

function message(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

function missing(error: unknown): boolean {
  // The engine now reports `cowiki:not_found` for absent pages, so the UI never
  // parses localized OS messages. The exact legacy strings stay for older IPC
  // paths; do not match arbitrary messages that merely end in an OS error
  // number, because `os error 3` is ESRCH on POSIX and a wrapped higher-level
  // error could carry an unrelated cause.
  const text = message(error);
  return errorCode(error) === 'ENOENT'
    || text === 'cowiki:not_found'
    || text === 'No such file or directory (os error 2)'
    || text === 'The system cannot find the file specified. (os error 2)'
    || text === 'The system cannot find the path specified. (os error 3)'
    || text === '系统找不到指定的文件。(os error 2)'
    || text === '系统找不到指定的路径。(os error 3)';
}

function markdownPath(path: string): void {
  const parts = path.split('/');
  if (!/\.md$/i.test(path) || path.includes('\\') || /^[a-z]:\//i.test(path)
    || parts.some((part) => !part || part.startsWith('.')) || parts.at(-1) === 'log.md') {
    throw new Error('Plugin page path must be a visible Space-relative Markdown path');
  }
}

export function createSpacePageAdapter(ports: SpacePagePorts, isCurrent: () => boolean): SpacePageAdapter {
  const guard = () => { if (!isCurrent()) throw new PluginUnavailableError(); };
  return {
    async read(path) {
      guard();
      markdownPath(path);
      try {
        const body = await ports.read(path);
        guard();
        return body;
      } catch (error) {
        guard();
        if (missing(error)) return null;
        throw error;
      }
    },
    async createOnly(path, body) {
      guard();
      markdownPath(path);
      try {
        await ports.createOnly(path, body);
        guard();
        return 'created';
      } catch (error) {
        guard();
        if (errorCode(error) === 'EEXIST' || message(error) === 'a page with this name already exists') return 'exists';
        throw error;
      }
    },
    async refresh() { guard(); await ports.refresh(); guard(); },
    async open(path) { guard(); markdownPath(path); await ports.open(path); guard(); },
  };
}
