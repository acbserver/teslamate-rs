import { useEffect, useRef } from 'preact/hooks';

/**
 * Props that make a non-button element (e.g. a clickable card) operable from
 * the keyboard: focusable, announced as a button, activated by Enter/Space.
 */
export function pressableProps(onPress: () => void) {
  return {
    role: 'button',
    tabIndex: 0,
    onClick: onPress,
    onKeyDown: (e: KeyboardEvent) => {
      if (e.target !== e.currentTarget) return;
      if (e.key === 'Enter' || e.key === ' ') {
        e.preventDefault();
        onPress();
      }
    },
  } as const;
}

/** Close a modal/dialog with the Escape key while it is open. */
export function useEscapeKey(active: boolean, onEscape: () => void) {
  const cbRef = useRef(onEscape);
  cbRef.current = onEscape;
  useEffect(() => {
    if (!active) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape' && !e.isComposing) cbRef.current();
    };
    document.addEventListener('keydown', onKey);
    return () => document.removeEventListener('keydown', onKey);
  }, [active]);
}
