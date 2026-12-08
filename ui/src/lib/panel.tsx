import { render } from 'preact';
import { createSheetHandle, holdModalSheet } from './sheetDrag';

export interface PanelOptions {
  title: string;
  label?: string;
  sub?: string;
  className?: string;
}
export interface PanelHost {
  /** History/live ownership stays with the host. Called after modal commit/focus. */
  opened(): void;
  /** Called once, after roots and document listeners are released. */
  closed(): void;
}
export interface PanelChrome {
  readonly dialog: HTMLDialogElement;
  /** Host-owned slot: Preact never renders or removes its descendants. */
  readonly body: HTMLDivElement;
  show(): void;
  destroy(): void;
}

function PanelHeader({ heading, sub, close }: { heading: string; sub?: string; close(): void }) {
  // Match the viewer's text helper: Instrument Sans needs separator side bearing.
  const spaced = (text: string) =>
    text.replace(/ · /g, '\u2009 · \u2009').replace(/^· /, '·\u2009 ');
  return (
    <>
      <div class="panel-t">{spaced(heading)}</div>
      {sub && <div class="panel-sub">{spaced(sub)}</div>}
      <button class="ibtn" type="button" aria-label="Close" onClick={close}>
        <svg
          viewBox="0 0 24 24"
          aria-hidden="true"
          fill="none"
          stroke="currentColor"
          stroke-width="1.8"
          stroke-linecap="round"
          stroke-linejoin="round"
        >
          <path d="M6 6l12 12M18 6L6 18" />
        </svg>
      </button>
    </>
  );
}

/** One-shot native modal, with a disjoint Preact header and imperative content slot. */
export function createPanelChrome(options: PanelOptions, host: PanelHost): PanelChrome {
  const dialog = document.createElement('dialog');
  dialog.className = 'panel' + (options.className ? ' ' + options.className : '');
  dialog.setAttribute('aria-label', options.label ?? options.title);
  const header = document.createElement('div');
  header.className = 'panel-h';
  const body = document.createElement('div');
  body.className = 'panel-b';
  body.tabIndex = -1;
  let disposed = false,
    shown = false,
    release = () => {};
  const close = () => {
    if (!disposed && dialog.open) destroy();
  };
  const cancel = (event: Event) => {
    // Native close events are queued. Release the modal and restore its
    // owner's focus now, before another control can accept keyboard input.
    event.preventDefault();
    close();
  };
  render(<PanelHeader heading={options.title} sub={options.sub} close={close} />, header);
  if (!dialog.classList.contains('full')) dialog.append(createSheetHandle(close));
  dialog.append(header, body);
  document.body.append(dialog);
  const backdrop = (event: MouseEvent) => {
    if (event.target === dialog) close();
  };
  function destroy() {
    if (disposed) return;
    disposed = true;
    dialog.removeEventListener('click', backdrop);
    dialog.removeEventListener('cancel', cancel);
    dialog.removeEventListener('close', destroy);
    release();
    if (dialog.open) dialog.close();
    render(null, header);
    dialog.remove();
    if (shown) host.closed();
  }
  dialog.addEventListener('click', backdrop);
  dialog.addEventListener('cancel', cancel);
  dialog.addEventListener('close', destroy);
  return {
    dialog,
    body,
    destroy,
    show() {
      if (disposed || shown || !dialog.isConnected) return;
      dialog.showModal();
      shown = true;
      release = holdModalSheet(dialog, body, close, !dialog.classList.contains('full'));
      body.focus({ preventScroll: true });
      host.opened();
    },
  };
}
