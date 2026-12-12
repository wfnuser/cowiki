/**
 * Desktop platform helpers. The window is the only source of truth here: the
 * renderer has no other way to know which shortcut glyph or setup hint fits.
 */

/** Apple hardware shows `⌘`; every other desktop shows `Ctrl`. */
export function isMacLike(): boolean {
  if (typeof navigator === 'undefined') return true;
  const platform = `${navigator.platform ?? ''} ${navigator.userAgent ?? ''}`;
  return /Mac|iPhone|iPad|iPod/i.test(platform);
}

/**
 * The glyph or prefix a keyboard shortcut shows on this platform: `⌘` on Apple
 * hardware, `Ctrl+` on Windows and Linux.
 */
export function modifierKey(): '⌘' | 'Ctrl+' {
  return isMacLike() ? '⌘' : 'Ctrl+';
}
