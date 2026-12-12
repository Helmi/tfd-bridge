/** The bridge serves the player; only there can it open the render folder in Explorer. */
export const canOpenRendersFolder = import.meta.env.VITE_BRIDGE === '1';

export function openRendersFolder(): void {
  void fetch('/player/api/open-renders', {method: 'POST'}).catch(() => undefined);
}
