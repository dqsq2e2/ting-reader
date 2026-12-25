import { useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { DatabaseBackup, ChevronRight } from 'lucide-react';
import apiClient from '../../core/api/client';
import { apiErrorMessage } from '../../core/api/errors';

export function LibraryBackup() {
  const { t } = useTranslation();
  const [busy, setBusy] = useState(false);
  const [message, setMessage] = useState('');
  const input = useRef<HTMLInputElement>(null);

  async function run(action: 'export' | 'restore' | 'cancel', file?: File) {
    if (busy || (action === 'restore' && (!file || !window.confirm(t('mine.restoreConfirm'))))) return;
    setBusy(true);
    setMessage('');
    try {
      if (action === 'export') {
        const { data } = await apiClient.get<Blob>('/api/v1/system/backup', { responseType: 'blob', timeout: 600000 });
        const link = document.createElement('a');
        link.href = URL.createObjectURL(data);
        link.download = `ting-reader-${new Date().toISOString().slice(0, 10)}.sqlite`;
        link.click();
        setTimeout(() => URL.revokeObjectURL(link.href), 60000);
      } else if (file) {
        const body = new FormData();
        body.append('backup', file);
        await apiClient.post('/api/v1/system/restore', body, { headers: { 'Content-Type': 'multipart/form-data' }, timeout: 600000 });
        setMessage(t('mine.restorePending'));
      } else {
        await apiClient.delete('/api/v1/system/restore');
        setMessage(t('mine.restoreCancelled'));
      }
    } catch (error) {
      setMessage(apiErrorMessage(error, t('mine.backupFailed')));
    } finally {
      setBusy(false);
    }
  }
  return (
    <details className="group px-4 py-3">
      <summary className="flex cursor-pointer items-center gap-3 list-none">
        <span className="rounded-xl p-2.5 text-teal-600 bg-teal-50 dark:bg-teal-900/20"><DatabaseBackup size={22} /></span>
        <span className="flex-1 font-bold text-slate-800 dark:text-white">{t('mine.backup')}</span>
        <ChevronRight size={18} className="text-slate-400 group-open:rotate-90" />
      </summary>
      <p className="my-3 text-sm text-slate-500 dark:text-slate-400">{t('mine.backupHint')}</p>
      <input ref={input} type="file" accept=".sqlite,.db" hidden onChange={event => {
        const file = event.target.files?.[0];
        event.target.value = '';
        if (file) void run('restore', file);
      }} />
      <fieldset disabled={busy} className="flex flex-wrap gap-4 text-sm font-medium text-primary-600 disabled:opacity-50">
        <button type="button" onClick={() => void run('export')}>{t('mine.backupExport')}</button>
        <button type="button" onClick={() => input.current?.click()}>{t('mine.backupRestore')}</button>
        <button type="button" onClick={() => void run('cancel')}>{t('mine.cancelRestore')}</button>
      </fieldset>
      <p className="mt-2 text-sm text-slate-500" role="status">{busy ? t('mine.backupWorking') : message}</p>
    </details>
  );
}
