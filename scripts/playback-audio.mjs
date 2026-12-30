// Generated tones let the browser prove which soundtrack it actually decoded.
// The fake dub has English commentary and Japanese dialogue. It must never
// replace a playing episode just because the release claims an English dub.
import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { writeFileSync } from 'node:fs';
import { join } from 'node:path';

const dual = 'Lab.S01E02.JPN-ENG.DUAL.1080p.mkv';
const hevc = 'Lab.S01E02.JPN-ENG.DUAL.1080p.HEVC.mkv';
const native = 'Lab.S01E02.Japanese.1080p.mkv';
const dubbed = 'Lab.S01E02.English.DUBBED.1080p.mkv';
const misleading = 'Lab.S01E02.English.DUBBED.1080p.Repack.mkv';
const external = 'Lab.S01E02.Japanese.External.1080p.mkv';

export const audioScenarios = {
  'audio-tracks': [dual],
  'audio-convert': [hevc],
  'audio-sources': [native, dubbed],
  'audio-cancel': [native, dubbed],
  'audio-reject': [native, misleading],
  'audio-fallback': [misleading],
  'audio-missing': [native],
  'audio-race': [misleading, dual],
  'audio-captions': [external],
};

export function makeAudioFixture(root, file) {
  if (file === external) {
    execFileSync('ffmpeg', ['-v', 'error', '-nostdin', '-f', 'lavfi', '-i', 'color=s=320x180:r=2',
      '-f', 'lavfi', '-i', 'sine=frequency=440:sample_rate=24000', '-metadata:s:a:0', 'language=jpn',
      '-t', '1230', '-c:a', 'aac', '-c:v', 'libx264', '-g', '8', '-preset', 'ultrafast', join(root, file)]);
    return;
  }
  const args = ['-v', 'error', '-nostdin', '-f', 'lavfi', '-i', 'testsrc2=size=512x288:rate=12',
    '-f', 'lavfi', '-i', 'sine=frequency=440:sample_rate=48000',
    '-f', 'lavfi', '-i', 'sine=frequency=880:sample_rate=48000'];
  // Simulate files with a forced default, a full SDH translation, then a
  // transcript of the dub. Give each distinguishable cues at every position.
  for (const label of ['Forced', 'Original', 'Dub']) {
    const path = join(root, label + '.srt');
    const stamp = (t) => new Date(t * 1000).toISOString().slice(11, 19) + ',000';
    writeFileSync(path, Array.from({ length: 40 }, (_, i) =>
      `${i + 1}\n${stamp(i * 4)} --> ${stamp(i * 4 + 4)}\n${label} caption\n`).join('\n'));
    args.push('-i', path);
  }
  args.push('-map', '0:v');
  if (file !== native) {
    args.push('-map', '2:a', '-metadata:s:a:0', 'language=eng', '-disposition:a:0', 'default');
    if (file === misleading) args.push('-metadata:s:a:0', 'title=Director Commentary');
  }
  if (file !== dubbed) {
    const index = file === native ? 0 : 1;
    args.push('-map', '1:a', '-metadata:s:a:' + index, 'language=jpn', '-disposition:a:' + index, '0');
  }
  args.push('-map', '3:s', '-map', '4:s', '-map', '5:s', '-metadata:s:s', 'language=eng',
    '-metadata:s:s:0', 'title=English', '-disposition:s:0', 'default+forced',
    '-metadata:s:s:1', 'title=English (SDH)', '-metadata:s:s:2', 'title=English (dub)',
    '-t', '160', '-c:a', 'aac', '-c:s', 'srt', '-c:v', file === hevc ? 'libx265' : 'libx264',
    '-g', '24', '-preset', 'ultrafast', '-threads', '3', '-pix_fmt', file === hevc ? 'yuv420p10le' : 'yuv420p');
  if (file === hevc) args.push('-x265-params', 'pools=3:log-level=error');
  execFileSync('ffmpeg', [...args, join(root, file)]);
}

export function externalCaptionResponse(url) {
  const { pathname, searchParams } = new URL(url);
  if (pathname.startsWith('/api/subtitles/')) {
    const kinds = searchParams.size ? ['sparse'] : ['forced', 'sparse', 'full'];
    return { json: { subtitles: kinds.map((id) => ({
      id, lang: 'eng', url: 'https://fixture.strem.io/' + id, m: id === 'sparse' ? 'h' : 'i',
      subtitleFileName: 'Lab.S01E02.1080p.WEB-GROUP-' + id + '.srt',
    })) } };
  }
  const full = searchParams.get('url')?.endsWith('/full');
  const stamp = (t) => new Date(t * 1000).toISOString().slice(11, 23);
  return { contentType: 'text/vtt', body: 'WEBVTT\n\n' + Array.from({ length: full ? 307 : 11 }, (_, i) =>
    `${stamp(i * 4)} --> ${stamp(i * 4 + 4)}\n${full ? 'Full' : 'Sparse'} caption\n`).join('\n') };
}

async function checkTone(page, expected) {
  await page.waitForFunction((frequency) => {
    const video = document.querySelector('video');
    if (!video || video.paused || video.readyState < 2) return false;
    if (!video.analyser) {
      const context = new AudioContext();
      const analyser = context.createAnalyser();
      context.createMediaElementSource(video).connect(analyser).connect(context.destination);
      video.analyser = analyser;
    }
    const analyser = video.analyser;
    const bins = new Uint8Array(analyser.frequencyBinCount);
    analyser.getByteFrequencyData(bins);
    const peak = bins.indexOf(Math.max(...bins)) * analyser.context.sampleRate / analyser.fftSize;
    return Math.abs(peak - frequency) < 24;
  }, expected, { timeout: 15000 });
}

export async function checkAudio(page, scenario, selected, releaseSwitch) {
  page.setDefaultTimeout(12000);
  const video = page.locator('video');
  const time = () => video.evaluate((v) => v.currentTime);
  const caption = (label) => page.getByText(label + ' caption', { exact: true }).first();
  async function change(from, to) {
    await page.mouse.move(200, 180);
    await page.getByRole('button', { name: 'Playback settings' }).click();
    await page.getByRole('button', { name: new RegExp('^Audio.*' + from) }).click();
    const position = await time();
    await page.getByRole('button', { name: new RegExp('^' + to) }).click();
    return position;
  }
  const english = scenario === 'audio-convert' || scenario === 'audio-race';
  try {
    await checkTone(page, english ? 880 : 440);
    assert((await time()) > (scenario === 'audio-race' ? 125 : 35), 'Lost the saved time on open');
    assert.equal(await page.getByText('How would you like to watch?').count(), 0);
    if (scenario === 'audio-captions') {
      await caption('Full').waitFor();
    } else if (english) {
      if (scenario === 'audio-convert') assert.equal(selected[0].video_transcode, true);
      assert.equal(selected[0].audio_language, 'en');
      await change('English', 'Japanese');
      await checkTone(page, 440);
      await caption('Original').waitFor();
    } else {
      await caption('Original').waitFor();
      assert.equal(await caption('Forced').count(), 0);
      if (scenario === 'audio-fallback' || scenario === 'audio-missing') {
        await page.getByText(/English audio unavailable. Playing in Japanese/).waitFor();
        assert.equal(await page.evaluate(() => localStorage.getItem('cubo.audio.default.v1')), 'dub');
      } else if (scenario === 'audio-cancel') {
        const pending = page.waitForRequest((req) => req.method() === 'POST' && req.url().endsWith('/v1/sessions'));
        const before = await change('Japanese', 'English');
        await pending;
        const notice = page.getByText(/Switching to English audio/);
        await notice.waitFor();
        await page.getByRole('button', { name: /^Japanese/ }).waitFor({ state: 'detached' });
        await change('Japanese', 'Japanese');
        await notice.waitFor({ state: 'hidden' });
        const closed = page.waitForResponse((res) =>
          res.request().method() === 'DELETE' && res.url().includes('/v1/sessions/'));
        releaseSwitch();
        assert((await closed).ok(), 'The cancelled session was not released');
        await checkTone(page, 440);
        assert((await time()) >= before);
        assert.equal(selected.length, 1);
        assert.equal(await page.evaluate(() => localStorage.getItem('cubo.audio.v1')), null);
      } else if (scenario === 'audio-reject') {
        const before = await change('Japanese', 'English');
        await page.getByText(/Keeping the current audio/).waitFor();
        await checkTone(page, 440);
        assert((await time()) >= before);
        assert.equal(selected.length, 1);
      } else {
        await page.keyboard.press('ArrowDown');
        await page.waitForFunction(() => document.querySelector('video')?.volume === 0.9);
        const before = await change('Japanese', 'English');
        await checkTone(page, 880);
        assert.equal(await video.evaluate((v) => v.volume), 0.9);
        assert((await time()) >= before - 0.5, 'Moving switch rewound');
        assert.equal(await caption('Original').count(), 0);
        await page.keyboard.press('c');
        await caption('Dub').waitFor();
        await page.keyboard.press('k');
        await page.waitForFunction(() => document.querySelector('video')?.paused);
        await page.keyboard.press('m');
        await page.waitForFunction(() => document.querySelector('video')?.muted);
        const pausedAt = await change('English', 'Japanese');
        await caption('Original').waitFor();
        assert(await video.evaluate((v) => v.paused), 'Switch unpaused the episode');
        assert(await video.evaluate((v) => v.muted && v.volume === 0.9), 'Switch changed the sound settings');
        assert(Math.abs(await time() - pausedAt) < 0.5, 'Paused switch lost its position');
        await page.keyboard.press('m');
        await page.keyboard.press('k');
        await checkTone(page, 440);
        assert.deepEqual(selected.map((s) => s.audio_language), ['ja', 'en', 'ja']);
        assert.equal(selected[0].filename === selected[1].filename, scenario === 'audio-tracks');
      }
    }
    console.log(scenario, 'passed', selected.map((s) => s.audio_language).join(' → '));
  } catch (error) {
    console.error(scenario, selected.map((s) => [s.filename, s.audio_language, s.resume]),
      await page.evaluate(() => [document.body.innerText.slice(-350), document.querySelector('video')?.currentTime]));
    throw error;
  }
}
