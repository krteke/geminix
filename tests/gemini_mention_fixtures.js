const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');

const source = fs.readFileSync(path.join(__dirname, '..', 'src', 'gemini_mention.js'), 'utf8');
assert.equal(source.includes('.click('), false, 'gemini_mention.js must stay strictly read-only');

class Element {
    constructor(tag, attrs = {}, text = '', children = [], rect = { left: 10, top: 20, width: 120, height: 32 }) {
        this.tagName = tag.toUpperCase();
        this.attrs = attrs;
        this._ownText = text;
        this.children = children;
        this.rect = rect;
        this.disabled = Object.hasOwn(attrs, 'disabled');
        this.className = attrs.class || '';
        for (const child of children) child.parentElement = this;
    }
    get innerText() {
        const parts = [];
        if (this._ownText) parts.push(this._ownText);
        for (const child of this.children) {
            const sub = child.innerText;
            if (sub) parts.push(sub);
        }
        return parts.join('\n');
    }
    getAttribute(name) { return this.attrs[name] ?? null; }
    hasAttribute(name) { return Object.hasOwn(this.attrs, name); }
    getBoundingClientRect() { return this.rect; }
    contains(other) {
        for (let cur = other; cur; cur = cur.parentElement) {
            if (cur === this) return true;
        }
        return false;
    }
    matches(selector) {
        return selector.split(',').some(rawPart => {
            const part = rawPart.trim();
            const segments = part.split(/\s+/);
            const selfSel = segments.at(-1);
            if (!this._matchesSimple(selfSel)) return false;
            if (segments.length === 1) return true;
            const ancestorSel = segments.slice(0, -1).join(' ');
            for (let p = this.parentElement; p; p = p.parentElement) {
                if (p.matches(ancestorSel)) return true;
            }
            return false;
        });
    }
    _matchesSimple(sel) {
        let rest = sel;
        const tagMatch = /^([a-zA-Z][\w-]*)/.exec(rest);
        if (tagMatch) {
            if (this.tagName.toLowerCase() !== tagMatch[1].toLowerCase()) return false;
            rest = rest.slice(tagMatch[0].length);
        }
        while (rest.length > 0) {
            if (rest.startsWith('.')) {
                const m = /^\.([\w-]+)/.exec(rest);
                assert.ok(m, `unsupported class selector ${sel}`);
                if (!this.className.split(/\s+/).includes(m[1])) return false;
                rest = rest.slice(m[0].length);
            } else if (rest.startsWith('[')) {
                const m = /^\[([\w-]+)(?:(\*?=)"([^"]*)")?\]/.exec(rest);
                assert.ok(m, `unsupported attr selector ${sel}`);
                const [, attr, op, val] = m;
                const actual = this.getAttribute(attr);
                if (actual === null) return false;
                if (op === '=' && actual !== val) return false;
                if (op === '*=' && !actual.includes(val)) return false;
                rest = rest.slice(m[0].length);
            } else {
                assert.fail(`unsupported simple selector ${sel}`);
            }
        }
        return true;
    }
    closest(selector) {
        for (let node = this; node; node = node.parentElement) {
            if (node.matches(selector)) return node;
        }
        return null;
    }
    querySelectorAll(selector) {
        const out = [];
        for (const child of this.children) {
            if (child.matches(selector)) out.push(child);
            out.push(...child.querySelectorAll(selector));
        }
        return out;
    }
    querySelector(selector) {
        return this.querySelectorAll(selector)[0] ?? null;
    }
}

const INPUT_SELECTORS = [
    'div.ql-editor[contenteditable="true"]',
    'rich-textarea [contenteditable="true"]',
    'div[role="textbox"][contenteditable="true"]',
];
const MENTION_OPTION_SELECTORS = [
    '.at-mentions-v2-item',
    '.cdk-overlay-container [role="menuitem"]',
    '.cdk-overlay-container [role="option"]',
    '[role="option"]',
    '[role="menuitem"]',
    'mat-option',
    '.mention-item',
    'gem-menu-item',
];
const MENTION_CHIP_SELECTORS = [
    '[data-at-mention-chip="true"]',
    '[data-chip-raw-text]',
    '.inline-chip-pill',
    '.inline-chip',
    '[contenteditable="false"][data-mention]',
    '[data-mention]',
    '[contenteditable="false"]',
    '[class*="mention"]',
    '[class*="chip"]',
    '[aria-selected="true"]',
];

function makeHarness(root) {
    const context = {
        document: {
            querySelectorAll: selector => root.querySelectorAll(selector),
            querySelector: selector => root.querySelector(selector),
        },
        isVis: el => !!el && el.getBoundingClientRect().width > 0 && el.getBoundingClientRect().height > 0 && !el.closest('[hidden]'),
        getComputedStyle: () => ({ display: 'block', visibility: 'visible', pointerEvents: 'auto', opacity: '1' }),
    };
    return vm.runInNewContext(`${source}\n({ findMentionOption, isMentionChipSelected })`, context);
}

// 1. Custom MCP item in Connectors v2 overlay (empty icon src, spaces in name).
{
    const body = new Element('body', {}, '', [
        new Element('div', { class: 'cdk-overlay-container' }, '', [
            new Element('div', { class: 'cdk-overlay-pane at-mentions-menu-redesign-panel' }, '', [
                new Element('infinite-scroller', { role: 'menu', class: 'at-mentions-v2-panel' }, '', [
                    new Element('button', {
                        role: 'menuitem',
                        class: 'at-mentions-v2-item at-mentions-v2-item--active',
                        'aria-label': 'Local Dev Mcp',
                    }, '', [
                        new Element('span', { class: 'at-mentions-v2-item-title' }, 'Local Dev Mcp'),
                    ], { left: 790, top: 548, width: 628, height: 36 }),
                ]),
            ]),
        ]),
    ]);
    const h = makeHarness(body);
    const match = h.findMentionOption(MENTION_OPTION_SELECTORS, 'local dev mcp');
    assert.equal(match.found, true);
    assert.equal(match.label, 'Local Dev Mcp');
    assert.equal(match.x, 790 + 314);
    assert.equal(match.y, 548 + 18);
    assert.ok(match.el);
}

// 2. Cold-start auto-chip without any Connectors overlay menu open.
{
    const body = new Element('body', {}, '', [
        new Element('input-area-v2', {}, '', [
            new Element('rich-textarea', {}, '', [
                new Element('div', { class: 'ql-editor inline-chips-enabled', contenteditable: 'true' }, '', [
                    new Element('p', {}, '', [
                        new Element('span', { class: 'inline-chip', 'data-chip-raw-text': '@Local Dev Mcp' }, '', [
                            new Element('span', {}, '\uFEFF'),
                            new Element('span', { contenteditable: 'false' }, '', [
                                new Element('span', {
                                    class: 'inline-chip-pill',
                                    'data-at-mention-chip': 'true',
                                    'data-doc-chip-title': 'Local Dev Mcp',
                                }, '', [
                                    new Element('span', { class: 'inline-chip-label' }, 'Local Dev Mcp'),
                                ]),
                            ]),
                            new Element('span', {}, '\uFEFF'),
                        ]),
                    ]),
                ]),
            ]),
        ]),
    ]);
    const h = makeHarness(body);
    const noMenu = h.findMentionOption(MENTION_OPTION_SELECTORS, 'Local Dev Mcp');
    assert.equal(noMenu.found, false);
    assert.equal(noMenu.menuVisible, false);
    assert.equal(h.isMentionChipSelected(INPUT_SELECTORS, MENTION_CHIP_SELECTORS, 'Local Dev Mcp'), true);
}

// 3. Plain typed @Geminix inside ql-editor.inline-chips-enabled MUST NOT false-positive as selected chip.
{
    const body = new Element('body', {}, '', [
        new Element('input-area-v2', {}, '', [
            new Element('rich-textarea', {}, '', [
                new Element('div', { class: 'ql-editor inline-chips-enabled', contenteditable: 'true' }, '@Geminix'),
            ]),
        ]),
    ]);
    const h = makeHarness(body);
    assert.equal(
        h.isMentionChipSelected(INPUT_SELECTORS, MENTION_CHIP_SELECTORS, 'Geminix'),
        false,
        'plain text @Geminix in editor must stay fail-closed',
    );
}

// 4. Disabled menu item is skipped and menuVisible still reports open panel.
{
    const body = new Element('body', {}, '', [
        new Element('div', { class: 'cdk-overlay-container' }, '', [
            new Element('div', { class: 'at-mentions-v2-panel' }, '', [
                new Element('button', { role: 'menuitem', class: 'at-mentions-v2-item', 'aria-disabled': 'true' }, 'Geminix'),
                new Element('button', { role: 'menuitem', class: 'at-mentions-v2-item' }, 'Other App'),
            ]),
        ]),
    ]);
    const h = makeHarness(body);
    const res = h.findMentionOption(MENTION_OPTION_SELECTORS, 'Geminix');
    assert.equal(res.found, false);
    assert.equal(res.menuVisible, true);
    assert.equal(JSON.stringify(res.candidates), JSON.stringify(['Other App']));
}

console.log('Gemini mention v2 and auto-chip fixtures passed');
