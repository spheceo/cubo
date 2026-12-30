import { useState } from 'react';
import { IoCheckmark, IoChevronBack, IoChevronForward } from 'react-icons/io5';
import {
  CAPTION_COLORS,
  type CaptionColor,
  type CaptionSize,
} from '@/lib/caption-prefs';
import {
  FRAMING_LABELS,
  type FramingMode,
} from '@/lib/framing-prefs';
import {
  SECTION_COLOR_OPTIONS,
  SECTION_KINDS,
  type SectionKind,
} from '@/lib/section-prefs';
import type { PlayerSubtitle, SubtitleSyncState } from './video-player';

type Panel =
  | 'root'
  | 'audio'
  | 'subtitles'
  | 'sync'
  | 'language'
  | 'size'
  | 'color'
  | 'framing'
  | 'sections'
  | 'section-color'
  | 'auto-skip';

const FRAMING_MODES: FramingMode[] = ['fit', 'fill-width', 'fill-height', 'auto'];

const SIZES: { value: CaptionSize; label: string }[] = [
  { value: 'small', label: 'Small' },
  { value: 'medium', label: 'Medium' },
  { value: 'large', label: 'Large' },
];

const SYNC_STEPS = [-0.5, -0.1, 0.1, 0.5] as const;

function formatSubtitleOffset(seconds: number): string {
  const rounded = Math.round(seconds * 100) / 100;
  const magnitude = Math.abs(rounded);
  const value = Number.isInteger(magnitude)
    ? magnitude.toFixed(1)
    : magnitude.toFixed(2).replace(/0$/, '');
  return `${rounded < 0 ? '-' : rounded > 0 ? '+' : ''}${value}s`;
}

/** Compact menu anchored above the gear. Root lists sections; everything
 *  caption-related lives INSIDE the Subtitles section — language, size, and
 *  color each get their own pane, keeping the root clean for new settings. */
export function PlayerSettings({
  subtitles,
  activeSubtitleId,
  onPickSubtitle,
  subtitleOffset = 0,
  onSubtitleOffsetChange,
  subtitleSyncState = 'idle',
  onResyncSubtitles,
  captionSize,
  onPickCaptionSize,
  captionColor,
  onPickCaptionColor,
  framing = 'fit',
  onPickFraming,
  autoSkipIntro = true,
  onToggleAutoSkipIntro,
  autoPlayNext = true,
  onToggleAutoPlayNext,
  sectionsVisible = true,
  onToggleSections,
  sectionColors,
  onPickSectionColor,
  audioOptions,
  activeAudio,
  onPickAudio,
}: {
  subtitles: PlayerSubtitle[];
  activeSubtitleId: string | null;
  onPickSubtitle: (id: string | null) => void;
  subtitleOffset?: number;
  onSubtitleOffsetChange?: (offset: number) => void;
  subtitleSyncState?: SubtitleSyncState;
  onResyncSubtitles?: () => void;
  captionSize: CaptionSize;
  onPickCaptionSize: (size: CaptionSize) => void;
  captionColor: CaptionColor;
  onPickCaptionColor: (color: CaptionColor) => void;
  framing?: FramingMode;
  onPickFraming?: (mode: FramingMode) => void;
  /** Whether detected intros skip themselves from a show's second episode. */
  autoSkipIntro?: boolean;
  onToggleAutoSkipIntro?: (enabled: boolean) => void;
  /** Whether the credits prompt counts down into the next episode. */
  autoPlayNext?: boolean;
  onToggleAutoPlayNext?: (enabled: boolean) => void;
  /** Whether intro/credits/etc. bands are drawn on the timeline. Detection
   *  and skip actions keep working either way — this is purely display. */
  sectionsVisible?: boolean;
  onToggleSections?: (visible: boolean) => void;
  /** Every section kind resolved to a concrete color (defaults applied). */
  sectionColors?: Record<SectionKind, string>;
  onPickSectionColor?: (kind: SectionKind, color: string) => void;
  /** Audio languages on offer (original, English dub); hidden when absent. */
  audioOptions?: { value: string; label: string }[];
  activeAudio?: string;
  onPickAudio?: (value: string) => void;
}) {
  const [panel, setPanel] = useState<Panel>('root');
  const [coloring, setColoring] = useState<SectionKind>('intro');
  const active = subtitles.find((track) => track.id === activeSubtitleId);
  const sizeLabel = SIZES.find((size) => size.value === captionSize)?.label ?? 'Medium';
  const colorEntry =
    CAPTION_COLORS.find((entry) => entry.value === captionColor) ?? CAPTION_COLORS[0];
  const framingLabel = FRAMING_LABELS[framing];
  const autoSkipLabel =
    autoSkipIntro && autoPlayNext
      ? 'On'
      : autoSkipIntro
        ? 'Intro'
        : autoPlayNext
          ? 'Credits'
          : 'Off';
  const colorFor = (kind: SectionKind) =>
    sectionColors?.[kind] ??
    SECTION_KINDS.find((entry) => entry.kind === kind)?.default ??
    '#52525b';
  const colorName = (hex: string) =>
    SECTION_COLOR_OPTIONS.find((option) => option.value === hex)?.label ?? 'Custom';
  const coloringEntry =
    SECTION_KINDS.find((entry) => entry.kind === coloring) ?? SECTION_KINDS[0];
  const syncSummary =
    subtitleSyncState === 'syncing'
      ? 'Syncing…'
      : Math.abs(subtitleOffset) >= 0.05
        ? formatSubtitleOffset(subtitleOffset)
        : subtitleSyncState === 'synced'
          ? 'Auto'
          : '0.0s';
  const syncStatus =
    subtitleSyncState === 'syncing'
      ? 'Syncing to audio…'
      : subtitleSyncState === 'synced'
        ? 'Auto-synced'
        : subtitleSyncState === 'failed'
          ? 'Auto-sync failed'
          : active?.loadWindow ? 'Timed to this file' : 'Manual';
  const nudgeSubtitleOffset = (delta: number) => {
    onSubtitleOffsetChange?.(Math.round((subtitleOffset + delta) * 100) / 100);
  };

  if (panel === 'subtitles') {
    return (
      <div
        role="dialog"
        aria-label="Playback settings"
        className="relative w-56 overflow-hidden rounded-xl border border-white/10 bg-black/92 py-1 shadow-2xl backdrop-blur-md"
      >
        <PaneHeader label="Subtitles" onBack={() => setPanel('root')} />
        <div className="border-t border-white/8">
          <SubRow label="Language" value={active?.label ?? 'Off'} onClick={() => setPanel('language')} />
          {onSubtitleOffsetChange ? (
            <SubRow label="Sync" value={syncSummary} onClick={() => setPanel('sync')} />
          ) : null}
          <SubRow label="Size" value={sizeLabel} onClick={() => setPanel('size')} />
          <SubRow
            label="Color"
            value={colorEntry.label}
            swatch={colorEntry.hex}
            onClick={() => setPanel('color')}
          />
        </div>
      </div>
    );
  }

  return (
    <div
      role="dialog"
      aria-label="Playback settings"
      className="relative w-56 overflow-hidden rounded-xl border border-white/10 bg-black/92 shadow-2xl backdrop-blur-md"
    >
      {panel === 'auto-skip' ? (
        <>
          <PaneHeader label="Auto-skip" onBack={() => setPanel('root')} />
          <div className="border-t border-white/8">
            {onToggleAutoSkipIntro ? (
              <SwitchRow
                label="Skip intros"
                checked={autoSkipIntro}
                onChange={onToggleAutoSkipIntro}
              />
            ) : null}
            {onToggleAutoPlayNext ? (
              <SwitchRow
                label="Play next episode"
                checked={autoPlayNext}
                onChange={onToggleAutoPlayNext}
              />
            ) : null}
          </div>
        </>
      ) : panel === 'sections' ? (
        <>
          <PaneHeader label="Timeline sections" onBack={() => setPanel('root')} />
          <div className="border-t border-white/8">
            <button
              type="button"
              onClick={() => onToggleSections?.(!sectionsVisible)}
              className="flex w-full cursor-pointer items-center justify-between gap-3 px-3.5 py-2.5 text-left text-sm text-white transition-colors hover:bg-white/8"
            >
              <span>Show sections</span>
              <span className="min-w-0 truncate text-white/45">
                {sectionsVisible ? 'On' : 'Off'}
              </span>
            </button>
          </div>
          <div className="border-t border-white/8">
            {SECTION_KINDS.map((entry) => (
              <SubRow
                key={entry.kind}
                label={entry.label}
                value={colorName(colorFor(entry.kind))}
                swatch={colorFor(entry.kind)}
                onClick={() => {
                  setColoring(entry.kind);
                  setPanel('section-color');
                }}
              />
            ))}
          </div>
        </>
      ) : panel === 'section-color' ? (
        <>
          <PaneHeader
            label={`${coloringEntry.label} color`}
            onBack={() => setPanel('sections')}
          />
          <div className="py-1">
            {SECTION_COLOR_OPTIONS.map((option) => (
              <OptionRow
                key={option.value}
                label={option.label}
                active={option.value === colorFor(coloring)}
                swatch={option.value}
                onClick={() => onPickSectionColor?.(coloring, option.value)}
              />
            ))}
          </div>
        </>
      ) : panel === 'sync' ? (
        <>
          <PaneHeader label="Subtitle sync" onBack={() => setPanel('subtitles')} />
          <div className="border-t border-white/8 px-3.5 py-3">
            <div className="flex items-baseline justify-between gap-3">
              <span className="text-sm text-white/45">Current offset</span>
              <span className="text-sm font-medium text-white">
                {formatSubtitleOffset(subtitleOffset)}
              </span>
            </div>
            <p className="mt-1 text-xs text-white/45">{syncStatus}</p>
          </div>
          <div className="grid grid-cols-4 gap-1.5 border-t border-white/8 px-3 py-2.5">
            {SYNC_STEPS.map((step) => (
              <button
                key={step}
                type="button"
                onClick={() => nudgeSubtitleOffset(step)}
                className="cursor-pointer rounded-md bg-white/8 px-1 py-1.5 text-xs font-medium text-white transition-colors hover:bg-white/10"
              >
                {formatSubtitleOffset(step)}
              </button>
            ))}
          </div>
          <div className="border-t border-white/8">
            <button
              type="button"
              onClick={() => onSubtitleOffsetChange?.(0)}
              className="w-full cursor-pointer px-3.5 py-2.5 text-left text-sm text-white transition-colors hover:bg-white/8"
            >
              Reset
            </button>
            {onResyncSubtitles && active && !active.loadWindow ? (
              <button
                type="button"
                onClick={onResyncSubtitles}
                className="w-full cursor-pointer border-t border-white/8 px-3.5 py-2.5 text-left text-sm text-white transition-colors hover:bg-white/8"
              >
                Auto-sync now
              </button>
            ) : null}
          </div>
        </>
      ) : panel === 'audio' ? (
        <>
          <PaneHeader label="Audio" onBack={() => setPanel('root')} />
          <div className="border-t border-white/8 py-1">
            {(audioOptions ?? []).map((option) => (
              <OptionRow
                key={option.value}
                label={option.label}
                active={option.value === activeAudio}
                onClick={() => onPickAudio?.(option.value)}
              />
            ))}
          </div>
        </>
      ) : panel === 'framing' ? (
        <>
          <PaneHeader label="Framing" onBack={() => setPanel('root')} />
          <div className="py-1">
            {FRAMING_MODES.map((mode) => (
              <OptionRow
                key={mode}
                label={FRAMING_LABELS[mode]}
                active={mode === framing}
                onClick={() => onPickFraming?.(mode)}
              />
            ))}
          </div>
        </>
      ) : panel === 'language' ? (
        <>
          <PaneHeader label="Language" onBack={() => setPanel('subtitles')} />
          <div className="max-h-56 overflow-y-auto border-t border-white/8">
            <OptionRow
              label="Off"
              active={activeSubtitleId === null}
              onClick={() => onPickSubtitle(null)}
            />
            {subtitles.map((track) => (
              <OptionRow
                key={track.id}
                label={track.label}
                active={track.id === activeSubtitleId}
                onClick={() => onPickSubtitle(track.id)}
              />
            ))}
          </div>
        </>
      ) : panel === 'size' ? (
        <>
          <PaneHeader label="Size" onBack={() => setPanel('subtitles')} />
          <div className="py-1">
            {SIZES.map((size) => (
              <OptionRow
                key={size.value}
                label={size.label}
                active={size.value === captionSize}
                onClick={() => onPickCaptionSize(size.value)}
              />
            ))}
          </div>
        </>
      ) : panel === 'color' ? (
        <>
          <PaneHeader label="Color" onBack={() => setPanel('subtitles')} />
          <div className="py-1">
            {CAPTION_COLORS.map((entry) => (
              <OptionRow
                key={entry.value}
                label={entry.label}
                active={entry.value === captionColor}
                swatch={entry.hex}
                onClick={() => onPickCaptionColor(entry.value)}
              />
            ))}
          </div>
        </>
      ) : (
        <>
          <button
            type="button"
            onClick={() => setPanel('framing')}
            className="flex w-full cursor-pointer items-center justify-between gap-3 px-3.5 py-2.5 text-left text-sm text-white transition-colors hover:bg-white/8"
          >
            <span>Framing</span>
            <span className="flex min-w-0 items-center gap-1 text-white/45">
              <span className="truncate">{framingLabel}</span>
              <IoChevronForward size={14} className="shrink-0" />
            </span>
          </button>
          {onToggleAutoSkipIntro || onToggleAutoPlayNext ? (
            <>
              <div className="border-t border-white/8" />
              <button
                type="button"
                onClick={() => setPanel('auto-skip')}
                className="flex w-full cursor-pointer items-center justify-between gap-3 px-3.5 py-2.5 text-left text-sm text-white transition-colors hover:bg-white/8"
              >
                <span>Auto-skip</span>
                <span className="flex min-w-0 items-center gap-1 text-white/45">
                  <span className="truncate">{autoSkipLabel}</span>
                  <IoChevronForward size={14} className="shrink-0" />
                </span>
              </button>
            </>
          ) : null}
          <div className="border-t border-white/8" />
          <button
            type="button"
            onClick={() => setPanel('sections')}
            className="flex w-full cursor-pointer items-center justify-between gap-3 px-3.5 py-2.5 text-left text-sm text-white transition-colors hover:bg-white/8"
          >
            <span>Timeline sections</span>
            <span className="flex min-w-0 items-center gap-1 text-white/45">
              <span className="truncate">{sectionsVisible ? 'On' : 'Off'}</span>
              <IoChevronForward size={14} className="shrink-0" />
            </span>
          </button>
          {audioOptions && audioOptions.length > 1 ? (
            <>
              <div className="border-t border-white/8" />
              <button
                type="button"
                onClick={() => setPanel('audio')}
                className="flex w-full cursor-pointer items-center justify-between gap-3 px-3.5 py-2.5 text-left text-sm text-white transition-colors hover:bg-white/8"
              >
                <span>Audio</span>
                <span className="flex min-w-0 items-center gap-1 text-white/45">
                  <span className="truncate">
                    {audioOptions.find((option) => option.value === activeAudio)?.label ?? 'Unverified'}
                  </span>
                  <IoChevronForward size={14} className="shrink-0" />
                </span>
              </button>
            </>
          ) : null}
          {subtitles.length > 0 ? (
            <>
              <div className="border-t border-white/8" />
              <button
                type="button"
                onClick={() => setPanel('subtitles')}
                className="flex w-full cursor-pointer items-center justify-between gap-3 px-3.5 py-2.5 text-left text-sm text-white transition-colors hover:bg-white/8"
              >
                <span>Subtitles</span>
                <span className="flex min-w-0 items-center gap-1 text-white/45">
                  <span className="truncate">{active?.label ?? 'Off'}</span>
                  <IoChevronForward size={14} className="shrink-0" />
                </span>
              </button>
            </>
          ) : null}
        </>
      )}
    </div>
  );
}

function SubRow({
  label,
  value,
  swatch,
  onClick,
}: {
  label: string;
  value: string;
  /** Optional color dot shown before the current value. */
  swatch?: string;
  onClick: () => void;
}) {
  return (
    <button
      type="button"
      onClick={onClick}
      className="flex w-full cursor-pointer items-center justify-between gap-3 px-3.5 py-2.5 text-left text-sm text-white transition-colors hover:bg-white/8"
    >
      <span>{label}</span>
      <span className="flex min-w-0 items-center gap-1.5 text-white/45">
        {swatch ? (
          <span
            className="inline-block size-3 shrink-0 rounded-full border border-white/25"
            style={{ backgroundColor: swatch }}
          />
        ) : null}
        <span className="truncate">{value}</span>
        <IoChevronForward size={14} className="shrink-0" />
      </span>
    </button>
  );
}

function SwitchRow({
  label,
  checked,
  onChange,
}: {
  label: string;
  checked: boolean;
  onChange: (checked: boolean) => void;
}) {
  return (
    <button
      type="button"
      role="switch"
      aria-checked={checked}
      onClick={() => onChange(!checked)}
      className="flex w-full cursor-pointer items-center justify-between gap-3 px-3.5 py-2.5 text-left text-sm text-white transition-colors hover:bg-white/8"
    >
      <span>{label}</span>
      <span
        aria-hidden
        className={`relative inline-flex h-4.5 w-8 shrink-0 items-center rounded-full transition-colors ${
          checked ? 'bg-white' : 'bg-white/20'
        }`}
      >
        <span
          className={`absolute size-3.5 rounded-full transition-[left,background-color] ${
            checked ? 'left-4 bg-black' : 'left-0.5 bg-white/80'
          }`}
        />
      </span>
    </button>
  );
}

function PaneHeader({ label, onBack }: { label: string; onBack: () => void }) {
  return (
    <button
      type="button"
      onClick={onBack}
      className="flex w-full cursor-pointer items-center gap-2 px-3.5 py-2.5 text-left text-sm text-white/70 transition-colors hover:bg-white/8 hover:text-white"
    >
      <IoChevronBack size={14} />
      {label}
    </button>
  );
}

function OptionRow({
  label,
  active = false,
  swatch,
  onClick,
}: {
  label: string;
  active?: boolean;
  /** Optional color dot shown before the label. */
  swatch?: string;
  onClick: () => void;
}) {
  return (
    <button
      type="button"
      onClick={onClick}
      className={`flex w-full cursor-pointer items-center justify-between gap-3 px-3.5 py-2 text-left text-sm transition-colors hover:bg-white/8 ${
        active ? 'text-white' : 'text-white/55 hover:text-white'
      }`}
    >
      <span className="flex min-w-0 items-center gap-2">
        {swatch ? (
          <span
            className="inline-block size-3 shrink-0 rounded-full border border-white/25"
            style={{ backgroundColor: swatch }}
          />
        ) : null}
        <span className="truncate">{label}</span>
      </span>
      {active ? <IoCheckmark size={14} className="shrink-0 text-white" /> : null}
    </button>
  );
}
