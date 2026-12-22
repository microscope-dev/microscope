/** The key someone pressed on its own, outside text and dialogs, or null. */
export function plainKey(event: KeyboardEvent): string | null {
  // Some keyboards type [ with AltGr, which Windows reports as Ctrl+Alt. Alt with a letter is
  // the browser's.
  const letter = /^[a-z]$/iu.test(event.key);
  const shortcut = event.metaKey || (event.ctrlKey && !event.altKey) || (event.altKey && letter);
  if (shortcut || event.defaultPrevented) {
    return null;
  }
  const at = event.target instanceof Element ? event.target : null;
  const typing = at?.closest(
    "input, textarea, select, [contenteditable]:not([contenteditable='false'])",
  );
  return typing || document.querySelector("dialog[open]") ? null : event.key;
}
