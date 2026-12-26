function mentionQueryAll(root, selector) {
    if (!root || !selector || typeof root.querySelectorAll !== 'function') return [];
    try { return Array.from(root.querySelectorAll(selector)); } catch (_) { return []; }
}

function mentionElementPoint(el) {
    if (!el || typeof el.getBoundingClientRect !== 'function') return null;
    const r = el.getBoundingClientRect();
    if (!r || !(r.width > 0 && r.height > 0)) return null;
    const left = typeof r.left === 'number' ? r.left : (typeof r.x === 'number' ? r.x : 0);
    const top = typeof r.top === 'number' ? r.top : (typeof r.y === 'number' ? r.y : 0);
    return { x: left + r.width / 2, y: top + r.height / 2, w: r.width, h: r.height };
}

function normalizeMentionText(text) {
    return String(text || '')
        .normalize('NFKC')
        .replace(/[\u200B-\u200D\uFEFF]/g, '')
        .trim();
}

function sanitizeMentionCandidate(text) {
    const cleaned = normalizeMentionText(text).replace(/\s+/g, ' ').trim();
    return cleaned.length > 60 ? cleaned.slice(0, 60) : cleaned;
}

function isMentionElementDisabled(el) {
    if (!el) return true;
    if (el.disabled === true || el.hasAttribute?.('disabled')) return true;
    if (el.getAttribute?.('aria-disabled') === 'true') return true;
    const cls = String(el.className?.baseVal ?? el.className ?? '').split(/\s+/);
    if (cls.includes('mat-mdc-menu-item-disabled') || cls.includes('disabled')) return true;
    if (el.closest?.('[hidden],[aria-hidden="true"],[inert]')) return true;
    return false;
}

function findMentionOption(selectors, target) {
    const needle = normalizeMentionText(target).replace(/^@/, '').toLowerCase();
    const collected = [];
    const seen = new Set();
    for (const q of selectors || []) {
        for (const el of mentionQueryAll(document, q)) {
            if (seen.has(el)) continue;
            seen.add(el);
            if (!isVis(el) || isMentionElementDisabled(el)) continue;
            const st = getComputedStyle(el);
            if (st.opacity === '0' || st.pointerEvents === 'none') continue;
            collected.push(el);
        }
    }
    // Prefer leaf actionable items: skip outer wrappers containing another candidate option.
    const leafItems = collected.filter(el => !collected.some(other => other !== el && el.contains?.(other)));

    const extractLines = (el) => {
        const titleEl = el.querySelector?.('.at-mentions-v2-item-title');
        const sources = [
            titleEl ? titleEl.innerText : null,
            el.getAttribute?.('aria-label'),
            el.innerText,
        ];
        const lines = [];
        for (const src of sources) {
            if (!src) continue;
            for (const rawLine of String(src).split(/\r?\n/)) {
                const line = normalizeMentionText(rawLine).replace(/^@/, '').trim();
                if (line) lines.push(line);
            }
        }
        return lines;
    };

    const candidates = [];
    const seenLabels = new Set();
    const entries = leafItems.map(el => {
        const lines = extractLines(el);
        const display = sanitizeMentionCandidate(lines[0] || '');
        if (display && !seenLabels.has(display) && candidates.length < 5) {
            seenLabels.add(display);
            candidates.push(display);
        }
        return { el, lines, display };
    });

    const prefixBadgeRe = /^(?:\s*[·•\-–—:|/]\s*.+|\s*\([^)]+\)|\s+(?:connector|skill|mcp|app|beta|new|preview|tool|tools|extension))$/i;
    let matched = null;
    if (needle) {
        matched = entries.find(({ lines }) => lines.some(line => line.toLowerCase() === needle))
            || entries.find(({ lines }) => lines.some(line => {
                const lower = line.toLowerCase();
                return lower.startsWith(needle) && prefixBadgeRe.test(lower.slice(needle.length));
            }));
    }

    if (matched) {
        const pt = mentionElementPoint(matched.el);
        return {
            found: true,
            x: pt ? pt.x : 0,
            y: pt ? pt.y : 0,
            w: pt ? pt.w : 0,
            h: pt ? pt.h : 0,
            label: matched.display,
            candidates,
            el: matched.el,
        };
    }

    let menuVisible = leafItems.length > 0;
    if (!menuVisible) {
        menuVisible = mentionQueryAll(document, '.at-mentions-v2-panel, .at-mentions-menu-redesign-panel').some(isVis);
    }
    return { found: false, menuVisible, candidates, el: null };
}

function isMentionChipSelected(inputSelectors, chipSelectors, target) {
    const needle = normalizeMentionText(target).replace(/^@/, '').toLowerCase();
    if (!needle) return false;

    const noiseLineRe = /^(?:close|remove|×|✕|✖|x)$/i;
    const trailingNoiseRe = /\s*(?:×|✕|✖|close|remove)$/i;
    const matchesTarget = (raw) => {
        const cleaned = normalizeMentionText(raw).replace(/^@/, '').trim().toLowerCase();
        if (!cleaned) return false;
        return cleaned === needle
            || cleaned === `remove ${needle}`
            || cleaned === `${needle} connector`
            || cleaned === `${needle} skill`
            || cleaned === `${needle} app`
            || cleaned === `remove ${needle} connector`
            || cleaned === `remove ${needle} skill`
            || cleaned === `remove ${needle} app`;
    };

    const chipMatches = (chip) => {
        const attrVals = [
            chip.getAttribute?.('data-doc-chip-title'),
            chip.getAttribute?.('data-chip-raw-text'),
            chip.getAttribute?.('data-mention'),
            chip.getAttribute?.('aria-label'),
            chip.querySelector?.('.inline-chip-label')?.innerText,
        ];
        if (attrVals.some(matchesTarget)) return true;
        const text = normalizeMentionText(chip.innerText);
        if (!text) return false;
        for (const rawLine of text.split(/\r?\n/)) {
            const line = normalizeMentionText(rawLine);
            if (!line || noiseLineRe.test(line)) continue;
            if (matchesTarget(line)) return true;
            const stripped = line.replace(trailingNoiseRe, '').trim();
            if (stripped && matchesTarget(stripped)) return true;
        }
        return false;
    };

    for (const selector of inputSelectors || []) {
        for (const input of mentionQueryAll(document, selector)) {
            if (!isVis(input)) continue;
            const scope = input.closest?.('input-area-v2, .input-area-container, form')
                || input.closest?.('rich-textarea, [role="group"]')
                || input.parentElement
                || input;
            const chipNodes = new Set();
            for (const q of chipSelectors || []) {
                for (const root of scope === input ? [input] : [input, scope]) {
                    for (const node of mentionQueryAll(root, q)) chipNodes.add(node);
                }
            }
            for (const el of chipNodes) {
                if (!el || el === input) continue;
                if (el.getAttribute?.('contenteditable') === 'true') continue;
                if (el.contains?.(input)) continue;
                if (!isVis(el) || el.closest?.('[hidden],[aria-hidden="true"],[inert]')) continue;
                if (chipMatches(el)) return true;
            }
        }
    }
    return false;
}
