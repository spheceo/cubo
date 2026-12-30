import { strict as assert } from 'node:assert';
import { test } from 'node:test';
import {
  audioCode, audioTargetFor, hasDialogue, loadAudioChoice, loadCaptionsOff, loadDefaultAudioChoice,
  offersDub, saveAudioChoice, saveCaptionsOff, saveDefaultAudioChoice, savedAudioTarget, sessionDialogue,
} from './audio-choice';

const dub = { original: 'ja', dub: 'en' };

function withStorage(run: (values: Map<string, string>) => void) {
  const old = Object.getOwnPropertyDescriptor(globalThis, 'localStorage');
  const values = new Map<string, string>();
  Object.defineProperty(globalThis, 'localStorage', { configurable: true, value: {
    getItem: (key: string) => values.get(key) ?? null,
    setItem: (key: string, value: string) => values.set(key, value),
  } });
  try {
    run(values);
  } finally {
    if (old) Object.defineProperty(globalThis, 'localStorage', old);
    else Reflect.deleteProperty(globalThis, 'localStorage');
  }
}

test('a fresh device and old mandatory prompts use the original without losing captions off', () => {
  withStorage((values) => {
    assert.equal(loadDefaultAudioChoice(), 'original');
    values.set('cubo.audio.v1', JSON.stringify({ 'tv:1': { choice: 'dub', captionsOff: true } }));
    assert.equal(savedAudioTarget('tv', 1, 'ja'), 'ja');
    assert.equal(loadCaptionsOff('tv', 1), true);
    assert.equal(saveDefaultAudioChoice('dub'), true);
    assert.deepEqual(savedAudioTarget('tv', 1, 'ja'), dub);
    assert.equal(loadCaptionsOff('tv', 1), true);
  });
});

test('a player choice follows a series until the device default changes', () => {
  withStorage(() => {
    saveDefaultAudioChoice('dub');
    saveAudioChoice('tv', 42, 'original');
    saveCaptionsOff('tv', 42, true);
    assert.equal(savedAudioTarget('tv', 42, 'ja'), 'ja');
    assert.deepEqual(savedAudioTarget('movie', 42, 'ja'), dub);
    assert.deepEqual(savedAudioTarget('tv', 43, 'ja'), dub);
    saveDefaultAudioChoice('original');
    saveDefaultAudioChoice('dub');
    assert.equal(loadAudioChoice('tv', 42), 'dub');
    assert.equal(loadCaptionsOff('tv', 42), true);
  });
});

test('English originals, regional tags and unknown original languages', () => {
  assert.equal(audioCode('eng_US'), 'en');
  assert.equal(audioCode('JPN'), 'ja');
  assert.equal(offersDub('en-GB'), false);
  assert.equal(offersDub('und'), false);
  assert.equal(audioTargetFor('dub', 'en'), 'en');
  assert.equal(audioTargetFor('dub', null), null);
  assert.deepEqual(audioTargetFor('dub', 'ja-JP'), dub);
});

test('only selected dialogue verifies a dub, unrelated untagged tracks cannot mask a mismatch', () => {
  const tracks = [
    { index: 1, language: 'it', default: true },
    { index: 2, language: null, default: false },
    { index: 3, language: 'eng', default: false, auxiliary: true },
    { index: 4, language: 'jpn', default: false },
    { index: 5, language: 'en-US', default: false },
  ];
  const selected = (audioIndex: number) => sessionDialogue({ audioTracks: tracks, audioIndex }, dub);
  assert.equal(hasDialogue(tracks.slice(0, 4), 'en'), false);
  assert.equal(hasDialogue(tracks, 'en'), true);
  assert.equal(selected(1).acceptable, false);
  assert.equal(selected(2).matches, false);
  assert.equal(selected(3).acceptable, false);
  assert.equal(selected(4).fallback, true);
  assert.equal(selected(4).acceptable, true);
  assert.equal(selected(5).matches, true);
  assert.equal(sessionDialogue({ audioTracks: tracks, audioIndex: 5 }, 'ja').fallback, true);
  assert.equal(sessionDialogue({}, 'ja').fallback, false);
  assert.equal(sessionDialogue({}, dub).matches, false);
});
