let database;

// Keep summaries small and load a search's result snapshot only when it is opened.
function openDatabase() {
  database ??= new Promise((resolve, reject) => {
    // Keep the original browser storage key so saved searches survive the rename.
    const request = indexedDB.open('ninive-search-history', 1);
    request.onupgradeneeded = () => {
      request.result.createObjectStore('searches', { keyPath: 'id' });
      request.result.createObjectStore('results');
    };
    request.onsuccess = () => resolve(request.result);
    request.onerror = () => reject(request.error);
  });
  return database;
}

async function read(store, method, ...args) {
  const db = await openDatabase();
  return new Promise((resolve, reject) => {
    const request = db.transaction(store).objectStore(store)[method](...args);
    request.onsuccess = () => resolve(request.result);
    request.onerror = () => reject(request.error);
  });
}

export function listSearches() {
  return read('searches', 'getAll');
}

export function readSearchResults(id) {
  return read('results', 'get', id);
}

// Current entries refer to a paged snapshot on the server. Older entries retain their local snapshots.
export async function saveSearch(search) {
  const db = await openDatabase();
  return new Promise((resolve, reject) => {
    const transaction = db.transaction('searches', 'readwrite');
    transaction.oncomplete = () => resolve();
    transaction.onabort = () => reject(transaction.error);
    transaction.objectStore('searches').put(search);
  });
}
