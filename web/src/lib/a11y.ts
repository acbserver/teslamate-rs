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
