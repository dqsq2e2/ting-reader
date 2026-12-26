import React, { useEffect, useMemo } from 'react';
import { useNavigate } from 'react-router';
import { useTranslation } from 'react-i18next';
import { CheckCircle2, ShieldAlert, XCircle } from 'lucide-react';
import {
  clearPendingFnosAuthState,
  FNOS_AUTH_MESSAGE_TYPE,
  parseFnosAuthCallback,
  readPendingFnosAuthState,
} from '../../core/utils/fnosSdk';

const FnosAuthCallbackPage: React.FC = () => {
  const { t } = useTranslation();
  const navigate = useNavigate();

  const { result, stateValid } = useMemo(() => {
    const parsed = parseFnosAuthCallback();
    const expectedState = readPendingFnosAuthState();
    const valid = !expectedState || !parsed.state || parsed.state === expectedState;
    return { result: parsed, stateValid: valid };
  }, []);

  useEffect(() => {
    if (stateValid) {
      clearPendingFnosAuthState();
    }
    if (stateValid && window.opener && !window.opener.closed) {
      try {
        window.opener.postMessage(
          { type: FNOS_AUTH_MESSAGE_TYPE, result },
          window.location.origin,
        );
      } catch {
        // Fallback UI lets the user return manually if opener communication fails.
      }
      window.close();
    }
  }, [result, stateValid]);

  const status = !stateValid ? 'error' : result.status || 'cancel';
  const isSuccess = status === 'success';
  const isCancel = status === 'cancel';

  return (
    <div className="min-h-screen flex items-center justify-center bg-slate-50 dark:bg-slate-950 p-4">
      <div className="w-full max-w-sm bg-white dark:bg-slate-900 rounded-3xl border border-slate-100 dark:border-slate-800 shadow-xl p-8 text-center space-y-5">
        <div
          className={`w-16 h-16 rounded-2xl mx-auto flex items-center justify-center ${
            isSuccess
              ? 'bg-emerald-50 text-emerald-600 dark:bg-emerald-900/20 dark:text-emerald-400'
              : isCancel
                ? 'bg-slate-100 text-slate-500 dark:bg-slate-800 dark:text-slate-400'
                : 'bg-red-50 text-red-500 dark:bg-red-900/20 dark:text-red-400'
          }`}
        >
          {isSuccess ? (
            <CheckCircle2 size={32} />
          ) : isCancel ? (
            <XCircle size={32} />
          ) : (
            <ShieldAlert size={32} />
          )}
        </div>
        <div className="space-y-1.5">
          <h1 className="text-xl font-bold text-slate-900 dark:text-white">
            {isSuccess
              ? t('adminLibraries.fnosAuthCallbackSuccess')
              : isCancel
                ? t('adminLibraries.fnosAuthCallbackCancelled')
                : t('adminLibraries.fnosAuthCallbackFailed')}
          </h1>
          <p className="text-sm text-slate-500 dark:text-slate-400">
            {t('adminLibraries.fnosAuthCallbackHint')}
          </p>
        </div>
        <button
          type="button"
          onClick={() => navigate('/admin/libraries', { replace: true })}
          className="w-full py-2.5 bg-primary-600 hover:bg-primary-700 text-white font-bold rounded-xl transition-colors text-sm"
        >
          {t('adminLibraries.fnosReturnToLibraries')}
        </button>
      </div>
    </div>
  );
};

export default FnosAuthCallbackPage;
