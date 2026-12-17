/**
 * Sorts `items` by where their key stands in `order`; an item whose key `order` lacks follows them all, keeping the
 * place it holds in `items`.
 */
export function inOrder<T>(items: readonly T[], order: readonly string[], keyOf: (item: T) => string): T[] {
  const rank = (item: T) => {
    const at = order.indexOf(keyOf(item));
    return at < 0 ? order.length : at;
  };
  return [...items].sort((a, b) => rank(a) - rank(b));
}

export const inSectionOrder = <T extends { name: string }>(items: readonly T[], order: readonly string[]) =>
  inOrder(items, order, (item) => item.name);

export function moveTo(keys: readonly string[], moved: string, to: number): string[] {
  const rest = keys.filter((key) => key !== moved);
  return [...rest.slice(0, to), moved, ...rest.slice(to)];
}

/**
 * The saved order `saved` with `moved` put just before the key that follows it in `shown`, the order the items show
 * in after the drag, or last when none does. Every other key keeps its place, shown or not, and a shown key the saved
 * order lacks joins it where it shows.
 */
export function placeAmong(saved: readonly string[], shown: readonly string[], moved: string): string[] {
  const full = [...saved, ...shown.filter((key) => !saved.includes(key))].filter((key) => key !== moved);
  const next = shown[shown.indexOf(moved) + 1];
  const at = next === undefined ? full.length : full.indexOf(next);
  return [...full.slice(0, at), moved, ...full.slice(at)];
}
