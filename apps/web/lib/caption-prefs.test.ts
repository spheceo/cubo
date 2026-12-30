import { strict as assert } from 'node:assert';
import { test } from 'node:test';
import { defaultSubtitleId, preferredSubtitleId, rankEmbeddedCaptions, type CaptionPrefs } from './caption-prefs';

test('switching dialogue changes the preferred caption script, preserving full text ahead of SDH', () => {
  const dubbed = { language: 'en', dub: true, hearingImpaired: false };
  const sdh = { language: 'en', dub: false, hearingImpaired: true };
  const translated = { ...sdh, hearingImpaired: false };
  assert.equal(rankEmbeddedCaptions([dubbed, sdh], null)[0], sdh);
  assert.equal(rankEmbeddedCaptions([dubbed, sdh, translated], null)[0], translated);
  assert.equal(rankEmbeddedCaptions([translated, sdh, dubbed], 'en')[0], dubbed);
});

const prefs = (language: string | null): CaptionPrefs => ({ enabled: true, language, size: 'medium', color: 'white' });
const tracks = ['ar', 'bg', 'cs', 'da', 'de', 'el', 'eng', 'es'].map((language) => ({ id: language, language }));

test('captions default to English wherever it sits in the list', () => {
  assert.equal(preferredSubtitleId(tracks, prefs(null)), 'eng');
});

test("the viewer's own caption language wins over English", () => {
  assert.equal(preferredSubtitleId(tracks, prefs('de')), 'de');
});

test('a saved language this title lacks falls back to English, then the first track', () => {
  assert.equal(preferredSubtitleId(tracks, prefs('ja')), 'eng');
  assert.equal(preferredSubtitleId(tracks.filter((track) => track.id !== 'eng'), prefs('ja')), 'ar');
});

test('captions off picks nothing', () => {
  assert.equal(preferredSubtitleId(tracks, { ...prefs(null), enabled: false }), null);
});

test('original-language audio defaults to English captions when available', () => {
  const captionsOff = { ...prefs('de'), enabled: false };
  assert.equal(defaultSubtitleId(tracks, captionsOff, true, false), 'eng');
  assert.equal(defaultSubtitleId(tracks.filter((track) => track.id !== 'eng'), captionsOff, true, false), null);
  assert.equal(defaultSubtitleId(tracks, captionsOff, false, false), null);
});

test('original-language captions respect the viewer’s saved choice', () => {
  assert.equal(defaultSubtitleId(tracks, prefs('de'), true, false), 'de');
  assert.equal(defaultSubtitleId(tracks, prefs('de'), true, true), null);
  assert.equal(defaultSubtitleId(tracks, prefs('de'), false, true), 'de');
});

test('an embedded track wins over the same language under another code', () => {
  const options = [{ id: 'embedded', language: 'en' }, { id: 'external', language: 'eng' }];
  assert.equal(preferredSubtitleId(options, prefs('eng')), 'embedded');
  assert.equal(preferredSubtitleId(options, prefs('en-US')), 'embedded');
  assert.equal(preferredSubtitleId([...options, { id: 'fr', language: 'fr' }], prefs('fra')), 'fr');
});
