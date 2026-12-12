import { describe, expect, it } from 'vitest';
import { detectLang, fill, translate } from './lang';
import { es } from './i18n.es';

const placeholders = (s: string) => [...s.matchAll(/\{(\w+)\}/g)].map((m) => m[1]).sort();

describe('i18n', () => {
  it('every Spanish string keeps the placeholders of its English key', () => {
    for (const [en, tr] of Object.entries(es)) {
      expect(placeholders(tr), en).toEqual(placeholders(en));
      expect(tr.trim(), en).not.toBe('');
    }
  });

  it('fills placeholders and leaves unknown ones', () => {
    expect(fill('{n} viewers', { n: 3 })).toBe('3 viewers');
    expect(fill('{a} and {b}', { a: 'x' })).toBe('x and {b}');
    expect(fill('no vars')).toBe('no vars');
  });

  it('translates to Spanish and falls back to the English text', () => {
    expect(translate('es', 'Streams')).toBe('Transmisiones');
    expect(translate('es', '{n} viewers', { n: 2 })).toBe('2 espectadores');
    expect(translate('es', 'some server error')).toBe('some server error');
    expect(translate('en', 'Streams')).toBe('Streams');
  });

  it('picks the stored choice, then the browser languages, then English', () => {
    expect(detectLang('en', ['es-PR'])).toBe('en');
    expect(detectLang('es', ['en-US'])).toBe('es');
    expect(detectLang(null, ['es-PR', 'en-US'])).toBe('es');
    expect(detectLang(null, ['fr-FR', 'en-GB', 'es'])).toBe('en');
    expect(detectLang('bogus', ['de-DE'])).toBe('en');
    expect(detectLang(null, [])).toBe('en');
  });
});
