import { useTheme } from '../theme';
import { useT } from '../i18n';

export function ThemeToggle() {
  const { effective, toggle } = useTheme();
  const t = useT();
  return (
    <button
      type="button"
      onClick={toggle}
      aria-label={t(effective === 'dark' ? 'Switch to light theme' : 'Switch to dark theme')}
      className="state-layer flex items-center justify-center rounded-full border-0 bg-transparent text-on-surface-variant"
      style={{ width: 48, height: 48 }}
    >
      <span className="ms" aria-hidden="true">
        {effective === 'dark' ? 'light_mode' : 'dark_mode'}
      </span>
    </button>
  );
}
