import { useLang } from '../i18n';

/** Switches the dashboard between English and Spanish; shows the language it
 * switches to. */
export function LangToggle() {
  const { lang, setLang, t } = useLang();
  const next = lang === 'es' ? 'en' : 'es';
  return (
    <button
      type="button"
      onClick={() => setLang(next)}
      aria-label={next === 'es' ? 'Cambiar a español' : 'Switch to English'}
      title={t('Language')}
      lang={next}
      className="state-layer flex items-center justify-center rounded-full border-0 bg-transparent text-sm font-medium text-on-surface-variant"
      style={{ width: 48, height: 48 }}
    >
      {next.toUpperCase()}
    </button>
  );
}
