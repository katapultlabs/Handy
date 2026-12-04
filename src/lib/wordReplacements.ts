import type { WordReplacement } from "@/bindings";

/** Longest word, form, or replacement the settings accept. */
export const MAX_TERM_LENGTH = 50;

const EDGE_QUOTES =
  /^["'\u201c\u201d\u2018\u2019]+|["'\u201c\u201d\u2018\u2019]+$/g;

/**
 * Cleans what the user typed: no markup characters, no quotes around the
 * term, single spaces. Apostrophes and quotes inside a word stay
 * ("O'Neil", "Catalyst's", "rock 'n' roll").
 */
export const normalizeTerm = (term: string) =>
  term
    .replace(/[<>]/g, "")
    .replace(/\s+/g, " ")
    .trim()
    .replace(EDGE_QUOTES, "")
    .trim();

/** Words and replacements compare without case, as the matcher does. */
export const sameTerm = (a: string, b: string) =>
  a.trim().toLocaleLowerCase() === b.trim().toLocaleLowerCase();

/** The backend stores the primary subtag ("en-US" -> "en"). */
export const languageKey = (code: string) =>
  code.split(/[-_]/)[0].toLowerCase();

/**
 * The "sounds like" forms of a Custom Word: the replacements that write it.
 * Indexes point into `replacements`, because a replacement has no id.
 */
export const formsOf = (word: string, replacements: WordReplacement[]) =>
  replacements
    .map((replacement, index) => ({ replacement, index }))
    .filter(({ replacement }) => sameTerm(replacement.to, word));

/** Replacements that write something other than a Custom Word. */
export const plainRules = (
  replacements: WordReplacement[],
  customWords: string[],
) =>
  replacements
    .map((replacement, index) => ({ replacement, index }))
    .filter(
      ({ replacement }) =>
        !customWords.some((word) => sameTerm(word, replacement.to)),
    );

/**
 * True when another replacement already listens for `from` in the same
 * language. Two rules for one sound in one language would fight.
 */
export const hasReplacementFor = (
  replacements: WordReplacement[],
  from: string,
  language: string | null | undefined,
  exceptIndex?: number,
) =>
  replacements.some(
    (replacement, index) =>
      index !== exceptIndex &&
      sameTerm(replacement.from, from) &&
      (replacement.language ?? null) === (language ?? null),
  );

/**
 * A learned correction becomes a Custom Word too when its target reads like
 * a name or a term: it has a capital letter ("Katalyst", "GitHub") or a
 * digit ("GPT-5"). "main" stays a plain rule.
 */
export const looksLikeName = (word: string) => /[\p{Lu}\d]/u.test(word);
