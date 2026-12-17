export const shortId = (hex: string) => `${hex.slice(0, 4)}…${hex.slice(-4)}`;

export const sentence = (text: string) => {
  const trimmed = text.trim();
  return /[.!?…]$/.test(trimmed) ? trimmed : `${trimmed}.`;
};
