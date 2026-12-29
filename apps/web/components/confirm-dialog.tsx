import { useId, useLayoutEffect, useRef } from 'react';
import { createPortal } from 'react-dom';

/** Keep the custom panel in the browser's top layer. A portal alone can
 *  still sit behind Core settings. Cancel is the first focusable control. */
export function ConfirmDialog({
  title,
  description,
  confirmLabel = 'Remove',
  onCancel,
  onConfirm,
}: {
  title: string;
  description: string;
  confirmLabel?: string;
  onCancel: () => void;
  onConfirm: () => void;
}) {
  const dialogRef = useRef<HTMLDialogElement>(null);
  const descriptionId = useId();

  useLayoutEffect(() => {
    const dialog = dialogRef.current!;
    const root = document.documentElement;
    const previous = root.style.overflow;
    root.style.overflow = 'hidden';
    dialog.showModal();
    return () => {
      dialog.close();
      root.style.overflow = previous;
    };
  }, []);

  return createPortal(
    <dialog
      ref={dialogRef}
      role="alertdialog"
      aria-modal="true"
      aria-label={title}
      aria-describedby={descriptionId}
      className="m-auto max-h-[calc(100dvh-3rem)] w-[calc(100%-3rem)] max-w-sm overflow-y-auto rounded-2xl bg-panel p-0 text-white shadow-2xl backdrop:bg-black/70 backdrop:backdrop-blur-sm"
      onCancel={onCancel}
      onKeyDown={(event) => {
        // Escape dismisses only this confirmation, leaving Core settings open.
        if (event.key === 'Escape') event.stopPropagation();
      }}
      onClick={(event) => {
        event.stopPropagation();
        if (event.target === event.currentTarget) onCancel();
      }}
    >
      <div className="p-6">
        <h3 className="text-xl font-semibold">{title}</h3>
        <p id={descriptionId} className="mt-2 text-sm leading-6 text-white/60">{description}</p>
        <div className="mt-6 flex flex-wrap justify-end gap-3">
          <button
            type="button"
            onClick={onCancel}
            className="cursor-pointer rounded-full bg-white/10 px-5 py-2 font-semibold transition-colors hover:bg-white/15"
          >
            Cancel
          </button>
          <button
            type="button"
            onClick={onConfirm}
            className="cursor-pointer rounded-full bg-white px-5 py-2 font-semibold text-black transition-colors hover:bg-white/85"
          >
            {confirmLabel}
          </button>
        </div>
      </div>
    </dialog>,
    document.body,
  );
}
