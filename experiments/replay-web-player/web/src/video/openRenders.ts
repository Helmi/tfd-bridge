/** The bridge serves the player; only there can it open the render folder in Explorer. */
export const canOpenRendersFolder = import.meta.env.VITE_BRIDGE === '1';

/** Where the bridge saves videos (`%USERPROFILE%\\Videos\\TFD Bridge Renders`), as shown to the user. */
export const RENDERS_FOLDER_LABEL = 'Videos\\TFD Bridge Renders';

export function openRendersFolder(): void {
  void fetch('/player/api/open-renders', {method: 'POST'}).catch(() => undefined);
}
