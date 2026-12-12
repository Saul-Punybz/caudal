import { es } from './i18n.es';

/** Dashboard languages. English is the source text: `t("Streams")` looks the
 * English string up in the Spanish table and falls back to it unchanged, so a
 * string nobody translated yet still reads fine. */
export type Lang = 'en' | 'es';

export type Vars = Record<string, string | number>;

/** `{name}` placeholders, filled from `vars`; an unknown one stays as written. */
export function fill(s: string, vars?: Vars): string {
  if (!vars) return s;
  return s.replace(/\{(\w+)\}/g, (m, k: string) => (k in vars ? String(vars[k]) : m));
}

export function translate(lang: Lang, s: string, vars?: Vars): string {
  return fill(lang === 'es' ? (es[s] ?? s) : s, vars);
}

export function detectLang(stored: string | null, navLangs: readonly string[]): Lang {
  if (stored === 'en' || stored === 'es') return stored;
  for (const l of navLangs) {
    const base = l.toLowerCase().split('-')[0];
    if (base === 'es') return 'es';
    if (base === 'en') return 'en';
  }
  return 'en';
}
