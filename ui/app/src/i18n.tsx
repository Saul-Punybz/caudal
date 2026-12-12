import { createContext, useCallback, useContext, useEffect, useMemo, useState } from 'react';
import type { ReactNode } from 'react';
import { detectLang, fill, translate, type Lang, type Vars } from './lang';

export type { Lang, Vars } from './lang';

const STORAGE_KEY = 'caudal-lang';

function readStored(): string | null {
  try {
    return localStorage.getItem(STORAGE_KEY);
  } catch {
    return null;
  }
}

function writeStored(lang: Lang) {
  try {
    localStorage.setItem(STORAGE_KEY, lang);
  } catch {
    // Best-effort only.
  }
}

interface LangContextValue {
  lang: Lang;
  setLang: (l: Lang) => void;
  t: (s: string, vars?: Vars) => string;
}

const LangContext = createContext<LangContextValue | null>(null);

export function LangProvider({ children }: { children: ReactNode }) {
  const [lang, setLangState] = useState<Lang>(() =>
    detectLang(readStored(), typeof navigator === 'undefined' ? [] : navigator.languages ?? [navigator.language]),
  );

  useEffect(() => {
    document.documentElement.lang = lang;
  }, [lang]);

  const setLang = useCallback((l: Lang) => {
    writeStored(l);
    setLangState(l);
  }, []);

  const t = useCallback((s: string, vars?: Vars) => translate(lang, s, vars), [lang]);
  const value = useMemo(() => ({ lang, setLang, t }), [lang, setLang, t]);
  return <LangContext.Provider value={value}>{children}</LangContext.Provider>;
}

/** Outside a provider (unit tests rendering one component) this is English. */
const english: LangContextValue = { lang: 'en', setLang: () => {}, t: (s, vars) => fill(s, vars) };

export function useLang(): LangContextValue {
  return useContext(LangContext) ?? english;
}

export function useT(): (s: string, vars?: Vars) => string {
  return useLang().t;
}
