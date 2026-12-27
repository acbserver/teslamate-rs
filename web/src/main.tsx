import { render } from 'preact';
import './styles/app.scss';
import { installChunkPreloadRecovery } from './lib/lazyChunk';
import { App } from './App';

installChunkPreloadRecovery();
render(<App />, document.getElementById('app')!);
