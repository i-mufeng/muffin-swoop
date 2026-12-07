import { createApp } from 'vue'
import App from './App.vue'
import './style.css'
import { loadSiteMetrics } from './site-metrics'

createApp(App).mount('#app')

if (import.meta.env.PROD) {
  loadSiteMetrics()
}
