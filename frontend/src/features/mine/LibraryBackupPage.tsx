import React, { useEffect, useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import {
  AlertCircle,
  AlertTriangle,
  CheckCircle2,
  DatabaseBackup,
  Download,
  Info,
  Loader2,
  Upload,
  X,
} from 'lucide-react';
import apiClient from '../../core/api/client';
import { apiErrorMessage } from '../../core/api/errors';
import BackButton from '../../shared/widgets/BackButton';

type BusyAction = 'export' | 'restore' | 'cancel' | null;

const LibraryBackupPage: React.FC = () => {
  const { t } = useTranslation();
  const [loadingStatus, setLoadingStatus] = useState(true);
  const [busyAction, setBusyAction] = useState<BusyAction>(null);
  const [pendingRestore, setPendingRestore] = useState(false);
  const [notice, setNotice] = useState<{ kind: 'success' | 'error'; text: string } | null>(null);
  const fileInputRef = useRef<HTMLInputElement>(null);

  useEffect(() => {
    let active = true;
    apiClient
      .get<{ pending?: boolean }>('/api/v1/system/restore')
      .then(({ data }) => {
        if (!active) return;
        setPendingRestore(Boolean(data?.pending));
      })
      .catch(() => {})
      .finally(() => {
        if (active) setLoadingStatus(false);
      });
    return () => {
      active = false;
    };
  }, []);

  const runAction = async (action: Exclude<BusyAction, null>, file?: File) => {
    if (busyAction) return;
    if (action === 'restore' && (!file || !window.confirm(t('mine.restoreConfirm')))) {
      return;
    }

    setBusyAction(action);
    setNotice(null);
    try {
      if (action === 'export') {
        const { data } = await apiClient.get<Blob>('/api/v1/system/backup', {
          responseType: 'blob',
          timeout: 600000,
        });
        const objectUrl = URL.createObjectURL(data);
        const link = document.createElement('a');
        link.href = objectUrl;
        link.download = `ting-reader-${new Date().toISOString().slice(0, 10)}.sqlite`;
        link.click();
        window.setTimeout(() => URL.revokeObjectURL(objectUrl), 60000);
        setNotice({ kind: 'success', text: t('mine.backupExportSuccess') });
      } else if (action === 'restore' && file) {
        const body = new FormData();
        body.append('backup', file);
        await apiClient.post('/api/v1/system/restore', body, {
          headers: { 'Content-Type': 'multipart/form-data' },
          timeout: 600000,
        });
        setPendingRestore(true);
        setNotice({ kind: 'success', text: t('mine.restorePending') });
      } else if (action === 'cancel') {
        await apiClient.delete('/api/v1/system/restore');
        setPendingRestore(false);
        setNotice({ kind: 'success', text: t('mine.restoreCancelled') });
      }
    } catch (error) {
      setNotice({
        kind: 'error',
        text: apiErrorMessage(error, t('mine.backupFailed')),
      });
    } finally {
      setBusyAction(null);
    }
  };

  return (
    <div className="flex-1 min-h-full flex flex-col p-4 sm:p-6 md:p-8 animate-in fade-in duration-500">
      <div className="max-w-4xl w-full mx-auto space-y-6">
        <div className="space-y-4">
          <BackButton fallback="/mine" />
          <div>
            <h1 className="text-2xl md:text-3xl font-bold text-slate-900 dark:text-white flex items-center gap-3">
              <DatabaseBackup size={28} className="text-primary-600 md:w-8 md:h-8 shrink-0" />
              {t('mine.backup')}
            </h1>
            <p className="text-sm md:text-base text-slate-500 dark:text-slate-400 mt-1">
              {t('mine.backupSubtitle')}
            </p>
          </div>
        </div>

        {notice && (
          <div
            role="status"
            className={`flex items-start justify-between gap-3 rounded-2xl border px-4 py-3.5 text-sm ${
              notice.kind === 'success'
                ? 'border-emerald-200 bg-emerald-50 text-emerald-700 dark:border-emerald-900/50 dark:bg-emerald-900/20 dark:text-emerald-300'
                : 'border-red-200 bg-red-50 text-red-600 dark:border-red-900/50 dark:bg-red-900/20 dark:text-red-300'
            }`}
          >
            <div className="flex items-start gap-2.5 min-w-0">
              {notice.kind === 'success' ? (
                <CheckCircle2 size={18} className="shrink-0 mt-0.5" />
              ) : (
                <AlertCircle size={18} className="shrink-0 mt-0.5" />
              )}
              <span className="font-medium leading-relaxed">{notice.text}</span>
            </div>
            <button
              type="button"
              onClick={() => setNotice(null)}
              className="shrink-0 rounded-lg p-1 opacity-70 hover:opacity-100"
              aria-label={t('common.cancel')}
            >
              <X size={16} />
            </button>
          </div>
        )}

        {pendingRestore && (
          <section className="rounded-3xl border border-amber-200 bg-amber-50 dark:border-amber-900/60 dark:bg-amber-900/20 p-5 md:p-6 shadow-sm">
            <div className="flex flex-col sm:flex-row sm:items-center justify-between gap-4">
              <div className="flex items-start gap-3.5 min-w-0">
                <div className="w-11 h-11 rounded-2xl bg-amber-100 dark:bg-amber-900/40 text-amber-600 dark:text-amber-400 flex items-center justify-center shrink-0">
                  <AlertTriangle size={22} />
                </div>
                <div className="min-w-0">
                  <h2 className="font-bold text-amber-900 dark:text-amber-200">
                    {t('mine.restorePendingTitle')}
                  </h2>
                  <p className="text-sm text-amber-800/90 dark:text-amber-300/90 mt-1 leading-relaxed">
                    {t('mine.restorePending')}
                  </p>
                </div>
              </div>
              <button
                type="button"
                disabled={Boolean(busyAction)}
                onClick={() => void runAction('cancel')}
                className="shrink-0 inline-flex items-center justify-center gap-2 px-4 py-2.5 rounded-xl bg-white dark:bg-slate-900 border border-amber-300 dark:border-amber-700 text-amber-800 dark:text-amber-200 hover:bg-amber-100/70 dark:hover:bg-amber-900/40 font-bold text-sm transition-colors disabled:opacity-50"
              >
                {busyAction === 'cancel' ? (
                  <Loader2 size={16} className="animate-spin" />
                ) : (
                  <X size={16} />
                )}
                {t('mine.cancelRestore')}
              </button>
            </div>
          </section>
        )}

        <div className="grid grid-cols-1 md:grid-cols-2 gap-6">
          <section className="bg-white dark:bg-slate-900 rounded-3xl border border-slate-100 dark:border-slate-800 shadow-sm p-6 flex flex-col justify-between gap-6">
            <div className="space-y-3">
              <div className="w-12 h-12 rounded-2xl bg-teal-50 dark:bg-teal-900/20 text-teal-600 dark:text-teal-400 flex items-center justify-center">
                <Download size={24} />
              </div>
              <div>
                <h2 className="text-lg font-bold text-slate-900 dark:text-white">
                  {t('mine.backupExport')}
                </h2>
                <p className="text-sm text-slate-500 dark:text-slate-400 mt-1 leading-relaxed">
                  {t('mine.backupExportDesc')}
                </p>
              </div>
            </div>
            <button
              type="button"
              disabled={Boolean(busyAction)}
              onClick={() => void runAction('export')}
              className="w-full py-3 px-4 bg-primary-600 hover:bg-primary-700 text-white font-bold rounded-xl shadow-lg shadow-primary-500/20 transition-all disabled:opacity-50 disabled:cursor-not-allowed flex items-center justify-center gap-2 text-sm"
            >
              {busyAction === 'export' ? (
                <Loader2 size={18} className="animate-spin" />
              ) : (
                <Download size={18} />
              )}
              {busyAction === 'export' ? t('mine.backupWorking') : t('mine.backupExport')}
            </button>
          </section>

          <section className="bg-white dark:bg-slate-900 rounded-3xl border border-slate-100 dark:border-slate-800 shadow-sm p-6 flex flex-col justify-between gap-6">
            <div className="space-y-3">
              <div className="w-12 h-12 rounded-2xl bg-amber-50 dark:bg-amber-900/20 text-amber-600 dark:text-amber-400 flex items-center justify-center">
                <Upload size={24} />
              </div>
              <div>
                <h2 className="text-lg font-bold text-slate-900 dark:text-white">
                  {t('mine.backupRestore')}
                </h2>
                <p className="text-sm text-slate-500 dark:text-slate-400 mt-1 leading-relaxed">
                  {t('mine.backupRestoreDesc')}
                </p>
              </div>
            </div>
            <div className="space-y-2">
              <input
                ref={fileInputRef}
                type="file"
                accept=".sqlite,.db"
                hidden
                onChange={(event) => {
                  const file = event.target.files?.[0];
                  event.target.value = '';
                  if (file) void runAction('restore', file);
                }}
              />
              <button
                type="button"
                disabled={loadingStatus || Boolean(busyAction) || pendingRestore}
                onClick={() => fileInputRef.current?.click()}
                className="w-full py-3 px-4 bg-slate-100 hover:bg-slate-200 dark:bg-slate-800 dark:hover:bg-slate-700 text-slate-800 dark:text-slate-100 font-bold rounded-xl transition-all disabled:opacity-50 disabled:cursor-not-allowed flex items-center justify-center gap-2 text-sm"
              >
                {busyAction === 'restore' ? (
                  <Loader2 size={18} className="animate-spin" />
                ) : (
                  <Upload size={18} />
                )}
                {busyAction === 'restore' ? t('mine.backupWorking') : t('mine.backupRestore')}
              </button>
              {pendingRestore && (
                <p className="text-xs text-slate-400 dark:text-slate-500 text-center">
                  {t('mine.backupRestoreDisabledHint')}
                </p>
              )}
            </div>
          </section>
        </div>

        <section className="bg-white dark:bg-slate-900 rounded-3xl border border-slate-100 dark:border-slate-800 shadow-sm p-5 md:p-6">
          <div className="flex items-start gap-3.5">
            <div className="w-10 h-10 rounded-xl bg-slate-100 dark:bg-slate-800 text-slate-500 dark:text-slate-400 flex items-center justify-center shrink-0">
              <Info size={20} />
            </div>
            <div className="min-w-0 space-y-1">
              <h2 className="text-sm font-bold text-slate-800 dark:text-slate-200">
                {t('mine.backupScopeTitle')}
              </h2>
              <p className="text-sm text-slate-500 dark:text-slate-400 leading-relaxed">
                {t('mine.backupHint')}
              </p>
            </div>
          </div>
        </section>
      </div>
    </div>
  );
};

export default LibraryBackupPage;
