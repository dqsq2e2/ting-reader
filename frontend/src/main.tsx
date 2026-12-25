import { StrictMode } from 'react'
import { createRoot } from 'react-dom/client'
import { registerSW } from 'virtual:pwa-register'
import './index.css'
import i18n from './core/i18n'
import { getGatewayBasePath } from './core/utils/runtimeUrl'
import App from './App.tsx'

if (!getGatewayBasePath()) {
  const updateSW = registerSW({
    onNeedRefresh() {
      if (confirm(i18n.t('pwa.refreshPrompt'))) {
        updateSW(true)
      }
    },
    onOfflineReady() {
      console.log(i18n.t('pwa.offlineReady'))
    },
  })
}

createRoot(document.getElementById('root')!).render(
  <StrictMode>
    <App />
  </StrictMode>,
)
