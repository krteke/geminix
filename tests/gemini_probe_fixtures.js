const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');

const source = fs.readFileSync(path.join(__dirname, '..', 'src', 'gemini_probe.js'), 'utf8');
const {
    hasVisibleApprovalCard,
    inspectApprovalCard,
    inspectContinuePrompt,
    isThinkingVisible,
    isToolRunningVisible,
    replyFingerprint,
    detectConnectingApp,
    readReplyText,
    collectReplyNodes,
} = vm.runInNewContext(
    `${source}\n({ hasVisibleApprovalCard, inspectApprovalCard, inspectContinuePrompt, isThinkingVisible, isToolRunningVisible, replyFingerprint, detectConnectingApp, readReplyText, collectReplyNodes })`,
);

assert.equal(source.includes('.click('), false, 'gemini_probe.js must never contain .click(');

class Element {
    constructor(tag, attrs, text, children) {
        this.tag = tag;
        this.attrs = attrs;
        this.innerText = text;
        this.children = children;
        for (const child of children) child.parentElement = this;
    }

    getAttribute(name) {
        return this.attrs[name] ?? null;
    }

    getBoundingClientRect() {
        if (this.attrs.rect) return this.attrs.rect;
        if (this.getAttribute('class') === 'invisible') {
            return { left: 0, top: 0, width: 0, height: 0 };
        }
        return { left: 10, top: 20, width: 80, height: 30 };
    }

    matches(selectors) {
        return selectors.split(',').some(selector => {
            const match = /^([\w-]+)?(?:\.([\w-]+))?(?:\[([\w-]+)(?:(\*?=)"([^"]*)")?\])?$/.exec(selector);
            assert.ok(match, `unsupported fixture selector ${selector}`);
            const [, tag, cls, attr, op, value] = match;
            if (tag && this.tag !== tag) return false;
            if (cls && !this.attrs.class?.split(/\s+/).includes(cls)) return false;
            if (!attr) return true;
            const actual = this.getAttribute(attr);
            if (actual === null) return false;
            if (op === '=') return actual === value;
            if (op === '*=') return actual.includes(value);
            return true;
        });
    }

    closest(selectors) {
        if (this.matches(selectors)) return this;
        return this.parentElement?.closest(selectors) ?? null;
    }

    querySelectorAll(selectors) {
        return this.children.flatMap(child => [
            ...(child.matches(selectors) ? [child] : []),
            ...child.querySelectorAll(selectors),
        ]);
    }
}

const node = (tag, attrs = {}, text = '', ...children) => new Element(tag, attrs, text, children);
const button = text => node('button', {}, text);
const card = (...children) => node('div', { role: 'alertdialog' }, '', ...children);
const group = (...children) => node('div', { class: 'card-actions' }, '', ...children);
const wrap = child => node('div', {}, '', child);
const heading = text => node('h2', {}, text, node('span', {}, text));
const selectors = ['button[aria-label*="Allow"]', 'button[aria-label*="允许"]', 'button[data-test-id*="allow"]'];
const visible = el => el.getAttribute('class') !== 'invisible';
const inlineV2Card = (disabledAttrs = {}) => node(
    'remy-confirmation-card-v2',
    { class: 'collapsible draft-approval' },
    '',
    node(
        'gem-banner',
        { class: 'remy-confirmation-card-v2 variant-overlay' },
        '',
        node(
            'div',
            { class: 'button-row' },
            '',
            node(
                'div',
                { class: 'button-group' },
                '',
                node('gem-button', disabledAttrs, '', node('button', disabledAttrs, "Don't allow")),
                node('gem-button', disabledAttrs, '', node('button', disabledAttrs, 'Allow once')),
                node('gem-button', disabledAttrs, '', node('button', disabledAttrs, 'Always allow')),
            ),
        ),
    ),
);
const fixtures = [
    ['English waiting title in a visible card', true, card(heading('Waiting for your input'))],
    ['Straight apostrophe', true, wrap(group(button('Allow once'), button("Don't allow")))],
    ['Curly apostrophe', true, card(button('Allow'), button('Don’t allow'))],
    ['Deny and controls in separate wrappers within a card', true, card(wrap(button('Allow')), wrap(button('Deny')))],
    ['Shared action group', true, group(wrap(button('Allow once')), wrap(button('Deny')))],
    ['Simplified Chinese', true, card(button('仅允许这一次'), button('不允许'))],
    ['Traditional Chinese', true, card(button('允許這次'), button('拒絕'))],
    ['Localized waiting title', true, card(heading('等待您的輸入'))],
    ['Accessible labels and role buttons', true, group(
        node('div', { role: 'button', 'aria-label': 'Allow once' }),
        node('div', { role: 'button', 'aria-label': 'Don’t allow' }),
    )],
    ['Hidden card with visible descendants in the fixture', false, node('div', { role: 'dialog', hidden: '' }, '',
        heading('Waiting for your input'), button('Allow'), button('Deny'),
    )],
    ['Hidden waiting title', false, card(node('h2', { class: 'invisible' }, 'Waiting for your input'))],
    ['Assistant prose about a card', false, node('message-content', {}, '',
        card(heading('Waiting for your input'), button('Allow'), button('Deny')),
    )],
    ['Active inline remy-confirmation-card-v2 inside message-content', true, node('message-content', {}, '',
        inlineV2Card(),
    )],
    ['Expired disabled remy-confirmation-card-v2 inside message-content', false, node('message-content', {}, '',
        inlineV2Card({ disabled: 'true', 'aria-disabled': 'true' }),
    )],
    ['Expired aria-disabled controls inside card', false, card(
        heading('Waiting for your input'),
        node('button', { 'aria-disabled': 'true' }, 'Allow once'),
        node('button', { 'aria-disabled': 'true' }, "Don't allow"),
    )],
    ['Inline v2 card inside user-query ignored', false, node('user-query', {}, '',
        inlineV2Card(),
    )],
    ['Unrelated Allow-named control', false, node('button', { 'aria-label': 'Allow notifications' })],
    ['Allow and Deny in separate regions', false, node('main', {}, '', wrap(button('Allow')), wrap(button('Deny')))],
];

for (const [name, expected, region] of fixtures) {
    assert.equal(hasVisibleApprovalCard(node('body', {}, '', region), selectors, visible), expected, name);
}

const tail = 'x'.repeat(240);
const before = `earlier text 1${tail}`;
const after = `earlier text 2${tail}`;
assert.equal(before.length, after.length);
assert.equal(before.slice(-240), after.slice(-240));
assert.notEqual(replyFingerprint(before), replyFingerprint(after));
assert.equal(replyFingerprint(before), replyFingerprint(before));

// Scope isolation: historical model-response approval card is ignored when a newer model-response exists.
{
    const doc = node(
        'body',
        {},
        '',
        node('model-response', {}, '', node('message-content', {}, '', inlineV2Card())),
        node('model-response', {}, '', node('message-content', {}, 'Follow-up completed.')),
    );
    assert.equal(hasVisibleApprovalCard(doc, selectors, visible), false, 'stale model-response approval card must be ignored');
    assert.equal(inspectApprovalCard(doc, selectors, visible), null);
}

// Active approval card inside latest model-response returns structured buttons, point, details, and fingerprint.
{
    const v2WithDetails = node(
        'remy-confirmation-card-v2',
        { class: 'collapsible draft-approval' },
        '',
        node('h3', {}, 'Confirm tool execution'),
        node('p', {}, 'Allow running safe_patch on src/lib.rs?'),
        node(
            'gem-banner',
            { class: 'remy-confirmation-card-v2' },
            '',
            node(
                'div',
                { class: 'button-group' },
                '',
                node('button', { rect: { left: 100, top: 200, width: 60, height: 24 } }, "Don't allow"),
                node('button', { rect: { left: 170, top: 200, width: 80, height: 24 } }, 'Allow once'),
                node('button', { rect: { left: 260, top: 200, width: 90, height: 24 } }, 'Always allow'),
            ),
        ),
    );
    const doc = node(
        'body',
        {},
        '',
        node('model-response', {}, '', node('message-content', {}, 'Earlier reply')),
        node('model-response', {}, '', node('message-content', {}, '', v2WithDetails)),
    );
    const info = inspectApprovalCard(doc, selectors, visible);
    assert.ok(info, 'latest model-response approval card must be detected');
    assert.equal(info.scope, 'latest_response');
    assert.equal(info.title, 'Confirm tool execution');
    assert.equal(info.details, 'Allow running safe_patch on src/lib.rs?');
    assert.equal(info.allow_once.label, 'Allow once');
    assert.equal(JSON.stringify(info.allow_once.point), JSON.stringify({ x: 210, y: 212, w: 80, h: 24 }));
    assert.equal(info.always_allow.label, 'Always allow');
    assert.equal(info.deny.label, "Don't allow");
    assert.equal(
        info.fingerprint,
        replyFingerprint('Confirm tool execution|Allow running safe_patch on src/lib.rs?|Allow once|Always allow|Don\'t allow'),
    );
}

// Overlay dialog takes priority over inline card in latestResponse; Chinese button separation works.
{
    const overlay = node(
        'div',
        { role: 'dialog', 'aria-label': '工具权限确认' },
        '',
        node('p', {}, '是否允许执行检查命令？'),
        node('button', {}, '允许一次'),
        node('button', {}, '始终允许'),
        node('button', {}, '不允许'),
    );
    const doc = node(
        'body',
        {},
        '',
        node('model-response', {}, '', node('message-content', {}, '', inlineV2Card())),
        overlay,
    );
    const info = inspectApprovalCard(doc, selectors, visible);
    assert.ok(info);
    assert.equal(info.scope, 'overlay');
    assert.equal(info.title, '工具权限确认');
    assert.equal(info.allow_once.label, '允许一次');
    assert.equal(info.always_allow.label, '始终允许');
    assert.equal(info.deny.label, '不允许');
}

// Safe when getBoundingClientRect is absent.
{
    const btnAllow = button('Allow once');
    const btnDeny = button('Deny');
    btnAllow.getBoundingClientRect = undefined;
    btnDeny.getBoundingClientRect = undefined;
    const doc = node('body', {}, '', card(btnAllow, btnDeny));
    const info = inspectApprovalCard(doc, selectors, visible);
    assert.ok(info);
    assert.equal(info.allow_once.point, null);
    assert.equal(info.deny.point, null);
}

// inspectContinuePrompt: detects valid continue buttons and excludes login/prose/stale buttons.
{
    const continueSelectors = ['button[data-test-id*="continue"]'];
    const loginDoc = node('body', {}, '', node('div', { class: 'login-box' }, '', button('Continue with Google')));
    assert.equal(inspectContinuePrompt(loginDoc, continueSelectors, visible), null, 'Continue with Google must be excluded');

    const proseDoc = node(
        'body',
        {},
        '',
        node('model-response', {}, '', node('message-content', {}, '', button('Continue'))),
    );
    assert.equal(inspectContinuePrompt(proseDoc, continueSelectors, visible), null, 'button inside plain message-content prose must be excluded');

    const staleDoc = node(
        'body',
        {},
        '',
        node('model-response', {}, '', node('div', { class: 'response-actions' }, '', button('Continue generating'))),
        node('model-response', {}, '', node('message-content', {}, 'Latest turn')),
    );
    assert.equal(inspectContinuePrompt(staleDoc, continueSelectors, visible), null, 'continue button in stale model-response must be excluded');

    const activeDoc = node(
        'body',
        {},
        '',
        node(
            'model-response',
            {},
            '',
            node(
                'div',
                { class: 'continue-container' },
                '',
                node('p', {}, 'Response paused due to length.'),
                node('button', { rect: { left: 40, top: 60, width: 120, height: 32 } }, 'Continue generating'),
            ),
        ),
    );
    const cont = inspectContinuePrompt(activeDoc, continueSelectors, visible);
    assert.ok(cont);
    assert.equal(cont.label, 'Continue generating');
    assert.equal(cont.prompt_text, 'Response paused due to length.');
    assert.equal(JSON.stringify(cont.point), JSON.stringify({ x: 100, y: 76, w: 120, h: 32 }));
    assert.equal(cont.fingerprint, replyFingerprint('Continue generating|Response paused due to length.'));

    const zhDoc = node('body', {}, '', node('div', { class: 'continue-container' }, '', button('继续生成')));
    const zhCont = inspectContinuePrompt(zhDoc, continueSelectors, visible);
    assert.ok(zhCont);
    assert.equal(zhCont.label, '继续生成');
}

// isThinkingVisible: active thinking in latestResponse true; collapsed/historical false.
{
    const activeDoc = node(
        'body',
        {},
        '',
        node('model-response', {}, '', node('model-thoughts', {}, '', node('div', { role: 'progressbar' }), node('span', {}, 'Thinking...'))),
    );
    assert.equal(isThinkingVisible(activeDoc, [], visible, true), true);

    const collapsedDoc = node(
        'body',
        {},
        '',
        node('model-response', {}, '', node('model-thoughts', {}, '', node('button', { 'aria-expanded': 'false' }, 'Show thinking'))),
    );
    assert.equal(isThinkingVisible(collapsedDoc, [], visible, false), false);

    const staleThinkingDoc = node(
        'body',
        {},
        '',
        node('model-response', {}, '', node('model-thoughts', { 'aria-busy': 'true' }, 'Thinking...')),
        node('model-response', {}, '', node('message-content', {}, 'Final answer')),
    );
    assert.equal(isThinkingVisible(staleThinkingDoc, [], visible, true), false);
}

// isToolRunningVisible: running tool card in latestResponse true; completed/historical false.
{
    const spinnerDoc = node(
        'body',
        {},
        '',
        node('model-response', {}, '', node('tool-call-card', {}, '', node('mat-progress-spinner', {}), node('span', {}, 'Calling workspace_snapshot'))),
    );
    assert.equal(isToolRunningVisible(spinnerDoc, [], visible), true);

    const runningTextDoc = node(
        'body',
        {},
        '',
        node('model-response', {}, '', node('div', { 'data-test-id': 'tool-call-card' }, 'Running safe_patch...')),
    );
    assert.equal(isToolRunningVisible(runningTextDoc, [], visible), true);

    const completedDoc = node(
        'body',
        {},
        '',
        node(
            'model-response',
            {},
            '',
            node('tool-call-card', {}, '', node('mat-icon', {}, 'check'), node('span', {}, 'Running safe_patch')),
        ),
    );
    assert.equal(isToolRunningVisible(completedDoc, [], visible), false);

    const staleToolDoc = node(
        'body',
        {},
        '',
        node('model-response', {}, '', node('tool-call-card', { 'aria-busy': 'true' }, 'Running...')),
        node('model-response', {}, '', node('message-content', {}, 'Done')),
    );
    assert.equal(isToolRunningVisible(staleToolDoc, [], visible), false);
}

// readReplyText & collectReplyNodes: zero-height fallback and truncated-delimiter recovery.
{
    const nonce = 'aabbcc1234';
    const complete = `[[[GL_RESULT_${nonce}]]]\nFull result\n[[[END_GL_RESULT_${nonce}]]]`;
    for (const rendered of ['', '   ', `[[[GL_RESULT_${nonce}]]]\nFu`, '[[[GL_RE']) {
        assert.equal(readReplyText({ innerText: rendered, textContent: complete }), complete);
    }
    assert.equal(readReplyText({ innerText: 'Formatted\nreply', textContent: 'Formattedreply' }), 'Formatted\nreply');
    assert.equal(readReplyText(undefined), '');

    const oldReply = { nodeType: 1, innerText: 'Old reply', textContent: 'Old reply' };
    const hiddenReply = { nodeType: 1, innerText: '', textContent: complete };
    const replyDoc = { querySelectorAll: selector => (selector === 'message-content' ? [oldReply, hiddenReply] : []) };
    const replyNodes = collectReplyNodes(replyDoc, ['message-content', 'model-response']);
    assert.equal(replyNodes.length, 2);
    assert.equal(readReplyText(replyNodes.at(-1)), complete);
    assert.equal(collectReplyNodes({ querySelectorAll: () => [true, null, 'not a node'] }, ['message-content']).length, 0);
}

// detectConnectingApp: detects live connecting indicators and ignores prose/code/user/stale turns.
const connectingFixtures = [
    ['English status inside model-response', 'Geminix', node('model-response', {}, '',
        node('div', { class: 'processing-state' }, 'Connecting to Geminix'),
    )],
    ['Material icon ligature + ellipsis', 'Geminix', node('model-response', {}, '',
        node('div', { role: 'status' }, 'sync\nConnecting to @Geminix…'),
    )],
    ['Simplified Chinese status', 'Geminix', node('model-response', {}, '',
        node('div', { role: 'status' }, '正在连接到 Geminix...'),
    )],
    ['Traditional Chinese status', 'Geminix', node('model-response', {}, '',
        node('extension-processing', {}, '正在連線至 Geminix'),
    )],
    ['Accessible aria-label spinner', 'Geminix', node('model-response', {}, '',
        node('div', { role: 'status', 'aria-label': 'Connecting to Geminix' }, ''),
    )],
    ['Status container inside message-content allowed', 'Geminix', node('model-response', {}, '',
        node('message-content', {}, '',
            node('tool-use', {}, '', node('span', {}, 'Connecting to Geminix')),
        ),
    )],
    ['Assistant markdown prose inside message-content ignored', null, node('model-response', {}, '',
        node('message-content', {}, '', node('p', {}, 'Connecting to Geminix')),
    )],
    ['User query mentioning Connecting to Geminix ignored', null, node('user-query', {}, 'Connecting to Geminix')],
    ['Composer draft ignored', null, node('div', { contenteditable: 'true' }, 'Connecting to Geminix')],
    ['Code block ignored', null, node('model-response', {}, '',
        node('pre', {}, '', node('code', {}, 'Connecting to Geminix')),
    )],
    ['Hidden status ignored', null, node('model-response', {}, '',
        node('div', { role: 'status', hidden: '' }, 'Connecting to Geminix'),
    )],
    ['Past tense Connected to Geminix ignored', null, node('model-response', {}, '',
        node('div', { role: 'status' }, 'Connected to Geminix'),
    )],
    ['Stopped earlier turn ignored when latest turn moved on', null, node('main', {}, '',
        node('model-response', {}, '', node('div', { role: 'status' }, 'Connecting to Geminix')),
        node('model-response', {}, '', node('message-content', {}, '', node('p', {}, 'Working on task'))),
    )],
];
for (const [name, expected, tree] of connectingFixtures) {
    assert.equal(detectConnectingApp(node('body', {}, '', tree), visible), expected, name);
}

console.log(`${fixtures.length} legacy fixtures + V2 probe fixtures, ${connectingFixtures.length} connecting fixtures, and reply helpers passed`);
