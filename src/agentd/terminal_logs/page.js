'use strict';

const output = document.getElementById('output');
const text = output.textContent;
const copy = document.getElementById('copy');
const search = document.getElementById('search');

copy.addEventListener('click', async () => {
    try {
        await navigator.clipboard.writeText(text);
        copy.textContent = 'Copied!';
    } catch {
        copy.textContent = 'Copy failed';
    }
});

document.getElementById('refresh').addEventListener('click', () => location.reload());
search.addEventListener('input', () => {
    if (!search.value) {
        output.textContent = text;
        return;
    }
    const escaped = search.value.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
    const pattern = new RegExp(escaped, 'gi');
    const fragment = document.createDocumentFragment();
    let offset = 0;
    for (const match of text.matchAll(pattern)) {
        fragment.append(text.slice(offset, match.index));
        const mark = document.createElement('mark');
        mark.textContent = match[0];
        fragment.append(mark);
        offset = match.index + match[0].length;
    }
    fragment.append(text.slice(offset));
    output.replaceChildren(fragment);
});
