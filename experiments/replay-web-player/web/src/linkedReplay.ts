/** `?replay=<name>`: the battle to open straight away (Battle Monitor's "Open in RePlayer"). */
export function linkedReplayName(search: string): string | undefined {
  const name = new URLSearchParams(search).get('replay')?.trim();
  return name || undefined;
}
