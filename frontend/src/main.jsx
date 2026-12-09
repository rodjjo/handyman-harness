import React from 'react';
import { createRoot } from 'react-dom/client';
import App from './App.jsx';
import { initTheme } from './theme.js';
import './index.css';

// Apply the stored theme before the first render (`index.html` already did it for
// the very first paint; this keeps it applied when the entry runs on its own).
initTheme();

createRoot(document.getElementById('root')).render(
  <React.StrictMode>
    <App />
  </React.StrictMode>
);
