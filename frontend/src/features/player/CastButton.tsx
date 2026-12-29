import { useCallback, useEffect, useRef, useState } from 'react';
import { Cast, RefreshCw, X } from 'lucide-react';
import { useTranslation } from 'react-i18next';
import apiClient from '../../core/api/client';
import { usePlayerStore } from '../../core/stores/playerStore';

type Device = { id: string; name: string };
type Action = 'cast' | 'pause' | 'play' | 'stop';

interface CastDialogProps {
  open: boolean;
  onClose: () => void;
}

export function CastDialog({ open, onClose }: CastDialogProps) {
  const { t } = useTranslation();
  const dialog = useRef<HTMLDialogElement>(null);
  const [devices, setDevices] = useState<Device[]>([]);
  const [busy, setBusy] = useState(false);
  const [status, setStatus] = useState('');

  const discover = useCallback(async () => {
    setBusy(true);
    setStatus(t('player.castSearching'));
    try {
      const { data } = await apiClient.get<Device[]>('/api/v1/dlna/devices');
      setDevices(data);
      setStatus(data.length ? t('player.castHint') : t('player.castEmpty'));
    } catch {
      setStatus(t('player.castError'));
    } finally {
      setBusy(false);
    }
  }, [t]);

  useEffect(() => {
    const el = dialog.current;
    if (!el) return;
    if (open) {
      if (!el.open) el.showModal();
      const timer = window.setTimeout(() => {
        void discover();
      }, 0);
      return () => window.clearTimeout(timer);
    } else if (el.open) {
      el.close();
    }
  }, [open, discover]);

  async function control(device: Device, action: Action) {
    const { currentChapter, currentTime } = usePlayerStore.getState();
    if (!currentChapter) return;
    setBusy(true);
    try {
      await apiClient.post('/api/v1/dlna/control', {
        device: device.id, action, chapter_id: currentChapter.id,
        position: Math.max(0, Math.floor(currentTime)),
      });
      const player = usePlayerStore.getState();
      if ((action === 'cast' || action === 'play') && player.isPlaying && player.currentChapter?.id === currentChapter.id) {
        player.togglePlay();
      }
      setStatus(t('player.castSent', { device: device.name }));
    } catch {
      setStatus(t('player.castError'));
    } finally {
      setBusy(false);
    }
  }

  return (
    <dialog
      ref={dialog}
      onClose={onClose}
      onCancel={(e) => {
        e.preventDefault();
        onClose();
      }}
      className="m-auto w-[min(90vw,420px)] rounded-2xl bg-white p-5 text-slate-800 dark:bg-slate-900 dark:text-white backdrop:bg-black/40"
      aria-label={t('player.castTitle')}
    >
      <div className="flex items-center justify-between gap-2 font-semibold">
        <span>{t('player.castTitle')}</span>
        <div className="flex items-center gap-1">
          <button
            type="button"
            disabled={busy}
            onClick={() => void discover()}
            aria-label={t('common.refresh', 'Refresh')}
            className="rounded-lg p-1 hover:bg-slate-100 dark:hover:bg-slate-800 disabled:opacity-50"
          >
            <RefreshCw size={17} className={busy ? 'animate-spin' : ''} />
          </button>
          <button
            type="button"
            onClick={onClose}
            aria-label={t('common.close')}
            className="rounded-lg p-1 hover:bg-slate-100 dark:hover:bg-slate-800"
          >
            <X size={20} />
          </button>
        </div>
      </div>
      <p role="status" className="my-3 text-sm text-slate-500 dark:text-slate-400">{status}</p>
      {devices.map(device => (
        <fieldset key={device.id} disabled={busy} className="flex flex-wrap items-center gap-3 py-2 disabled:opacity-50">
          <button className="mr-auto max-w-full truncate font-semibold text-primary-600" onClick={() => control(device, 'cast')}>{device.name}</button>
          {(['play', 'pause', 'stop'] as const).map(action => (
            <button className="text-sm" key={action} onClick={() => control(device, action)}>{t(`player.castControls.${action}`)}</button>
          ))}
        </fieldset>
      ))}
    </dialog>
  );
}

export function CastButton() {
  const { t } = useTranslation();
  const [open, setOpen] = useState(false);

  return (
    <>
      <button
        className="rounded-full p-2 text-slate-700 dark:text-white hover:bg-white/50 dark:hover:bg-slate-800/60"
        onClick={() => setOpen(true)}
        title={t('player.castTitle')}
      >
        <Cast size={22} />
      </button>
      <CastDialog open={open} onClose={() => setOpen(false)} />
    </>
  );
}
