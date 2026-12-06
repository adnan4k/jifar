/** Languages a meeting can be recorded in. `om` is transcribed by Addis
 * Scribe, `en` by Gemini (see `jifar-providers`). */
export const MEETING_LANGUAGES = [
  { code: "om", label: "Afaan Oromo" },
  { code: "en", label: "English" },
] as const;

export const languageLabel = (code: string): string =>
  MEETING_LANGUAGES.find((l) => l.code === code)?.label ?? code;

/** The provider whose key transcribes `code`. */
export const asrVendor = (code: string): string => (code === "en" ? "Gemini" : "Addis AI");
