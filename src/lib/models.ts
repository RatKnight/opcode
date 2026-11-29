/**
 * RatKnight fork: the model choices, in one place.
 *
 * The ids are Claude Code aliases, which always point at the latest model of
 * that family, so new releases need no code change. "default" sends no
 * --model flag, so Claude Code uses whatever you have configured.
 */
export type ModelId = "default" | "fable" | "opus" | "sonnet" | "haiku";

export const MODEL_OPTIONS: { id: ModelId; name: string; shortName: string; description: string }[] = [
  { id: "default", name: "My default", shortName: "D", description: "Whatever Claude Code is set to use" },
  { id: "fable", name: "Fable", shortName: "F", description: "Latest Fable model" },
  { id: "opus", name: "Opus", shortName: "O", description: "More capable, for complex tasks" },
  { id: "sonnet", name: "Sonnet", shortName: "S", description: "Faster, efficient for most tasks" },
  { id: "haiku", name: "Haiku", shortName: "H", description: "Fastest and lightest" },
];

/** Display name for a stored model value (unknown values are shown as-is). */
export function modelLabel(id: string | undefined | null): string {
  return MODEL_OPTIONS.find((m) => m.id === id)?.name ?? id ?? "My default";
}
