function normalizeProbeText(text, maxLen) {
    const cleaned = String(text || '').normalize('NFKC').trim().replace(/\s+/g, ' ');
    return typeof maxLen === 'number' && cleaned.length > maxLen ? cleaned.slice(0, maxLen) : cleaned;
}

function normalizeControlLabel(text) {
    return String(text || '').normalize('NFKC').replace(/[‘’]/g, "'")
        .trim().replace(/\s+/g, ' ').replace(/[.!?:。！？：]+$/u, '').toLowerCase();
}

function elementPoint(el) {
    if (!el || typeof el.getBoundingClientRect !== 'function') return null;
    const r = el.getBoundingClientRect();
    if (!r || !(r.width > 0 && r.height > 0)) return null;
    const left = typeof r.left === 'number' ? r.left : (typeof r.x === 'number' ? r.x : 0);
    const top = typeof r.top === 'number' ? r.top : (typeof r.y === 'number' ? r.y : 0);
    return { x: left + r.width / 2, y: top + r.height / 2, w: r.width, h: r.height };
}

function safeMatches(el, selector) {
    if (!el || !selector || typeof el.matches !== 'function') return false;
    try { return el.matches(selector); } catch (_) { return false; }
}

function safeQueryAll(root, selector) {
    if (!root || !selector || typeof root.querySelectorAll !== 'function') return [];
    try { return Array.from(root.querySelectorAll(selector)); } catch (_) { return []; }
}

function latestVisibleModelResponse(document, isVisible) {
    const hidden = '[hidden],[aria-hidden="true"],[inert]';
    const responses = safeQueryAll(document, 'model-response')
        .filter(el => el && isVisible(el) && !el.closest(hidden));
    return {
        responses,
        latestResponse: responses.length > 0 ? responses[responses.length - 1] : null,
    };
}

function collectNonControlText(node, controlsSelector, visibleFn, excludeNode) {
    if (!node || node === excludeNode || !visibleFn(node) || safeMatches(node, controlsSelector)) return '';
    const parts = [];
    if (node.childNodes && typeof node.childNodes.length === 'number') {
        for (const child of Array.from(node.childNodes)) {
            if (child.nodeType === 3) {
                const txt = String(child.nodeValue || '').trim();
                if (txt) parts.push(txt);
            } else if (child.nodeType === 1) {
                const sub = collectNonControlText(child, controlsSelector, visibleFn, excludeNode);
                if (sub) parts.push(sub);
            }
        }
        return parts.join(' ');
    }
    const children = Array.isArray(node.children) ? node.children : [];
    if (children.length > 0) {
        for (const child of children) {
            const sub = collectNonControlText(child, controlsSelector, visibleFn, excludeNode);
            if (sub) parts.push(sub);
        }
        if (parts.length > 0) return parts.join(' ');
    }
    return String(node.innerText || '').trim();
}

function inspectApprovalCard(document, approvalSelectors, isVisible) {
    const controls = 'button,[role="button"]';
    const inlineCards = 'remy-confirmation-card-v2,gem-banner.remy-confirmation-card-v2';
    const overlayCards = 'dialog,[role="dialog"],[role="alertdialog"],.cdk-overlay-pane,.cdk-overlay-container';
    const cards = `dialog,mat-card,[role="dialog"],[role="alertdialog"],[data-test-id*="confirmation"],[data-test-id*="approval"],[data-test-id*="tool-call-card"],${inlineCards}`;
    const groups = 'mat-card-actions,[role="group"],[data-test-id*="actions"],.card-actions,.confirmation-actions,.approval-actions,.button-group,.button-row';
    const headings = 'h1,h2,h3,h4,h5,h6,[role="heading"],[data-test-id*="title"]';
    const prose = 'message-content,.model-response-text,[data-test-id="message-content"],user-query';
    const hidden = '[hidden],[aria-hidden="true"],[inert]';
    const disabled = '[disabled],[aria-disabled="true"]';
    const broadRegion = 'html,body,main,model-response,[role="main"],[role="log"],[role="toolbar"]';
    const { latestResponse } = latestVisibleModelResponse(document, isVisible);
    const inInlineCard = el => !!el.closest(inlineCards) && !el.closest('user-query');
    const inScope = el => {
        if (!el || el.closest('user-query')) return false;
        const owner = el.closest('model-response');
        return !owner || owner === latestResponse;
    };
    const visible = el => !!el && isVisible(el) && !el.closest(hidden)
        && (!el.closest(prose) || inInlineCard(el)) && inScope(el);
    const enabledControl = el => !el.disabled && !el.closest(disabled);
    const waits = /^(?:waiting for your input|(?:正在)?等待(?:(?:你|您)(?:的)?|用户|使用者)?(?:输入|輸入|确认|確認|操作))$/u;
    const alwaysAllowRe = /^(?:always allow|(?:始终|始終|总是|總是)(?:允许|允許))$/u;
    const allowOnceRe = /^(?:allow(?: once| this time)?|(?:仅|僅|只)?(?:允许|允許)(?:一次|这一次|這一次|此次|这次|這次)?)$/u;
    const denyRe = /^(?:don't allow|do not allow|deny|decline|reject|不(?:允许|允許)|拒[绝絕])$/u;

    function findWaitingTitleNode(region) {
        const titles = [...(region.children || []), ...safeQueryAll(region, headings)];
        return titles.find(node => visible(node) && !safeMatches(node, controls)
            && ((node.children || []).length === 0 || safeMatches(node, headings))
            && waits.test(normalizeControlLabel(node.innerText))) || null;
    }

    function hasWaitingTitle(region) {
        if (waits.test(normalizeControlLabel(region.getAttribute?.('aria-label')))) return true;
        return !!findWaitingTitleNode(region);
    }

    function classifyButton(control) {
        const rawLabels = [control.innerText, control.getAttribute?.('aria-label')];
        const normLabels = rawLabels.map(normalizeControlLabel);
        if (normLabels.some(text => denyRe.test(text))) return 'deny';
        if (normLabels.some(text => alwaysAllowRe.test(text))) return 'always_allow';
        if (normLabels.some(text => allowOnceRe.test(text))
            || (approvalSelectors || []).some(q => safeMatches(control, q))) {
            return 'allow_once';
        }
        return null;
    }

    function promoteRegion(region) {
        let target = region;
        const enclosingCard = region.closest(cards);
        if (enclosingCard && visible(enclosingCard) && !safeMatches(enclosingCard, broadRegion)) {
            target = enclosingCard;
        }
        const outerInline = target.parentElement?.closest(inlineCards);
        if (outerInline && visible(outerInline) && !safeMatches(outerInline, broadRegion)) {
            target = outerInline;
        }
        return target;
    }

    function regionScope(region) {
        if (region.closest('model-response')) return 'latest_response';
        if (region.closest(overlayCards)) return 'overlay';
        return 'document';
    }

    const byRegion = new Map();
    const controlList = safeQueryAll(document, controls);
    for (let idx = 0; idx < controlList.length; idx++) {
        const control = controlList[idx];
        if (!visible(control) || !enabledControl(control)) continue;
        const kind = classifyButton(control);
        if (!kind) continue;
        const bit = kind === 'deny' ? 2 : 1;
        const parent = control.parentElement;
        for (const rawRegion of [parent, parent?.closest(groups), parent?.closest(cards)]) {
            if (visible(rawRegion) && !safeMatches(rawRegion, broadRegion)) {
                const entry = byRegion.get(rawRegion) || { bits: 0, order: idx };
                entry.bits |= bit;
                entry.order = idx;
                byRegion.set(rawRegion, entry);
            }
        }
    }

    const matchedRegions = new Map();
    for (const [region, info] of byRegion) {
        if (info.bits === 3 || hasWaitingTitle(region)) {
            const promoted = promoteRegion(region);
            const prev = matchedRegions.get(promoted);
            if (!prev || info.order >= prev.order) {
                matchedRegions.set(promoted, { region: promoted, order: info.order });
            }
        }
    }

    const allCards = safeQueryAll(document, cards);
    for (let idx = 0; idx < allCards.length; idx++) {
        const card = allCards[idx];
        if (!visible(card) || safeMatches(card, controls) || !hasWaitingTitle(card)) continue;
        const cardControls = safeQueryAll(card, controls).filter(visible);
        if (cardControls.length === 0 || cardControls.some(enabledControl)) {
            const promoted = promoteRegion(card);
            if (!matchedRegions.has(promoted)) {
                matchedRegions.set(promoted, { region: promoted, order: controlList.length + idx });
            }
        }
    }

    if (matchedRegions.size === 0) return null;

    const scopeRank = scope => (scope === 'overlay' ? 3 : scope === 'latest_response' ? 2 : 1);
    const best = Array.from(matchedRegions.values())
        .map(item => ({ ...item, scope: regionScope(item.region) }))
        .sort((a, b) => scopeRank(b.scope) - scopeRank(a.scope) || b.order - a.order)[0];

    const region = best.region;
    let allowOnce = null;
    let alwaysAllow = null;
    let deny = null;
    for (const control of safeQueryAll(region, controls)) {
        if (!visible(control) || !enabledControl(control)) continue;
        const kind = classifyButton(control);
        if (!kind) continue;
        const rawDisplay = [control.innerText, control.getAttribute?.('aria-label')]
            .find(v => normalizeProbeText(v, 160).length > 0) || '';
        const btnInfo = {
            label: normalizeProbeText(rawDisplay, 160),
            point: elementPoint(control),
        };
        if (kind === 'allow_once' && !allowOnce) allowOnce = btnInfo;
        else if (kind === 'always_allow' && !alwaysAllow) alwaysAllow = btnInfo;
        else if (kind === 'deny' && !deny) deny = btnInfo;
    }

    const headingNode = safeQueryAll(region, headings)
        .find(node => visible(node) && !safeMatches(node, controls) && normalizeProbeText(node.innerText, 160).length > 0)
        || findWaitingTitleNode(region);
    const titleRaw = headingNode
        ? headingNode.innerText
        : (region.getAttribute?.('aria-label') || '');
    const title = normalizeProbeText(titleRaw, 160);
    const details = normalizeProbeText(
        collectNonControlText(region, controls, visible, headingNode),
        400,
    );
    const fingerprint = replyFingerprint([
        title,
        details,
        allowOnce?.label || '',
        alwaysAllow?.label || '',
        deny?.label || '',
    ].join('|'));

    return {
        title,
        details,
        fingerprint,
        scope: best.scope,
        allow_once: allowOnce,
        always_allow: alwaysAllow,
        deny,
    };
}

function hasVisibleApprovalCard(document, approvalSelectors, isVisible) {
    return inspectApprovalCard(document, approvalSelectors, isVisible) !== null;
}

function inspectContinuePrompt(document, continueSelectors, isVisible) {
    const controls = 'button,[role="button"]';
    const hidden = '[hidden],[aria-hidden="true"],[inert]';
    const disabled = '[disabled],[aria-disabled="true"]';
    const navOrUser = 'bard-sidenav,side-navigation-content,nav,[role="navigation"],user-query,conversation-list,[data-test-id="all-conversations"]';
    const prose = 'message-content,.model-response-text,[data-test-id="message-content"]';
    const allowedInProse = 'remy-confirmation-card-v2,gem-banner,mat-card,mat-card-actions,[role="group"],[role="dialog"],[role="alertdialog"],[data-test-id*="actions"],[data-test-id*="continue"],[data-test-id*="confirmation"],.card-actions,.button-group,.button-row,.response-actions,.continue-container';
    const promptContainers = 'dialog,[role="dialog"],[role="alertdialog"],mat-card,gem-banner,remy-confirmation-card-v2,[data-test-id*="continue"],[data-test-id*="actions"],.card-actions,.continue-container,.response-actions';
    const broadRegion = 'html,body,main,model-response,[role="main"],[role="log"],[role="toolbar"]';
    const { latestResponse } = latestVisibleModelResponse(document, isVisible);
    const visible = el => !!el && isVisible(el) && !el.closest(hidden);
    const enabledControl = el => !el.disabled && !el.closest(disabled);
    const excludeRe = /continue with\b|sign in|log in|login|google account|使用\s*google|登录|登入|继续浏览|cookie/iu;
    const continueRe = /^(?:continue(?: generating| response| writing| task| working)?|keep going|resume(?: generating| task)?|(?:点击)?继续(?:生成|执行|輸出|输出|完成|运行|任務|任务)?)$/u;

    const candidates = [];
    const controlList = safeQueryAll(document, controls);
    for (let idx = 0; idx < controlList.length; idx++) {
        const control = controlList[idx];
        if (!visible(control) || !enabledControl(control)) continue;
        if (control.closest(navOrUser)) continue;
        const owner = control.closest('model-response');
        if (owner && owner !== latestResponse) continue;
        if (control.closest(prose) && !control.closest(allowedInProse)) continue;
        const rawLabels = [control.innerText, control.getAttribute?.('aria-label')];
        const normLabels = rawLabels.map(normalizeControlLabel);
        if (normLabels.some(text => excludeRe.test(text))) continue;
        const matched = normLabels.some(text => continueRe.test(text))
            || (continueSelectors || []).some(q => safeMatches(control, q));
        if (!matched) continue;
        const displayRaw = rawLabels.find(v => normalizeProbeText(v, 160).length > 0) || '';
        const displayLabel = normalizeProbeText(displayRaw, 160);
        if (!displayLabel) continue;
        const container = control.closest(promptContainers) || control.parentElement;
        const promptText = container && visible(container) && !safeMatches(container, broadRegion)
            ? normalizeProbeText(collectNonControlText(container, controls, visible, null), 300)
            : '';
        const rank = control.closest('dialog,[role="dialog"],[role="alertdialog"],.cdk-overlay-pane') ? 3
            : owner === latestResponse ? 2 : 1;
        candidates.push({
            rank,
            order: idx,
            label: displayLabel,
            prompt_text: promptText,
            fingerprint: replyFingerprint([displayLabel, promptText].join('|')),
            point: elementPoint(control),
        });
    }
    if (candidates.length === 0) return null;
    candidates.sort((a, b) => b.rank - a.rank || b.order - a.order);
    const best = candidates[0];
    return {
        label: best.label,
        prompt_text: best.prompt_text,
        fingerprint: best.fingerprint,
        point: best.point,
    };
}

function isThinkingVisible(document, thinkingSelectors, isVisible, hasStopButton) {
    const hidden = '[hidden],[aria-hidden="true"],[inert]';
    const spinnerSel = 'mat-spinner,mat-progress-spinner,mat-progress-bar,[role="progressbar"],[aria-busy="true"],.loading-spinner';
    const { latestResponse } = latestVisibleModelResponse(document, isVisible);
    if (!latestResponse) return false;
    const visible = el => !!el && isVisible(el) && !el.closest(hidden);
    const staticThoughtRe = /^(?:show thinking|hide thinking|thought for\b|显示思考|隐藏思考|已思考)/iu;
    const activeThoughtRe = /^(?:thinking|reasoning|思考中|正在思考)/iu;

    function hasVisibleSpinner(root) {
        if (root.getAttribute?.('aria-busy') === 'true') return true;
        return safeQueryAll(root, spinnerSel).some(visible);
    }

    function isStaticCollapsed(el) {
        if (el.getAttribute?.('aria-expanded') === 'false') return true;
        const toggle = safeQueryAll(el, 'button,[role="button"]')
            .find(btn => visible(btn) && btn.getAttribute?.('aria-expanded') === 'false');
        if (toggle) return true;
        const txt = normalizeProbeText(el.innerText || el.getAttribute?.('aria-label') || '', 120);
        return staticThoughtRe.test(txt);
    }

    const thoughtNodes = safeQueryAll(latestResponse, 'model-thoughts,[data-test-id*="thought"],.model-thoughts');
    for (const node of thoughtNodes) {
        if (!visible(node)) continue;
        if (hasVisibleSpinner(node)) return true;
        if (hasStopButton && !isStaticCollapsed(node)) {
            const txt = normalizeProbeText(node.innerText || node.getAttribute?.('aria-label') || '', 120);
            if (activeThoughtRe.test(txt)) return true;
        }
    }

    for (const q of thinkingSelectors || []) {
        for (const el of safeQueryAll(latestResponse, q)) {
            if (!visible(el)) continue;
            if (hasVisibleSpinner(el)) return true;
            if (!isStaticCollapsed(el)) {
                const txt = normalizeProbeText(el.innerText || el.getAttribute?.('aria-label') || '', 120);
                if (hasStopButton || activeThoughtRe.test(txt)) return true;
            }
        }
    }
    return false;
}

function isToolRunningVisible(document, toolRunningSelectors, isVisible) {
    const hidden = '[hidden],[aria-hidden="true"],[inert]';
    const spinnerSel = 'mat-spinner,mat-progress-spinner,mat-progress-bar,[role="progressbar"],[aria-busy="true"],.loading-spinner';
    const toolCards = '[data-test-id*="tool-call"],[data-test-id*="tool-use"],[data-test-id*="tool-card"],[data-test-id*="function-call"],tool-call-card,remy-tool-call-card,extension-card,.tool-call-card';
    const doneMarkers = '[data-test-id*="complete"],[data-test-id*="done"],[data-test-id*="success"],.check-icon,.completed-icon';
    const doneIconNames = /^(?:check|check_circle|check_circle_outline|done|done_all|task_alt|error|cancel|close)$/i;
    const runningRe = /\b(?:running|executing|calling|in progress|working on|searching|reading|writing|fetching)\b|正在(?:运行|执行|调用|读取|搜索|处理)|执行中|运行中/iu;
    const completedRe = /\b(?:completed|finished|succeeded|failed|cancelled|canceled|denied)\b|已完成|已结束|已取消|已拒绝|执行完成|运行完成/iu;
    const { latestResponse } = latestVisibleModelResponse(document, isVisible);
    if (!latestResponse) return false;
    const visible = el => !!el && isVisible(el) && !el.closest(hidden);

    function hasDoneMarker(root) {
        if (safeQueryAll(root, doneMarkers).some(visible)) return true;
        for (const icon of safeQueryAll(root, 'mat-icon')) {
            if (!visible(icon)) continue;
            if (doneIconNames.test(normalizeProbeText(icon.innerText || icon.getAttribute?.('aria-label') || '', 40))) {
                return true;
            }
        }
        return false;
    }

    for (const q of toolRunningSelectors || []) {
        for (const el of safeQueryAll(latestResponse, q)) {
            if (!visible(el)) continue;
            if (el.getAttribute?.('aria-busy') === 'false') continue;
            if (!hasDoneMarker(el)) return true;
        }
    }

    for (const card of safeQueryAll(latestResponse, toolCards)) {
        if (!visible(card)) continue;
        if (card.getAttribute?.('aria-busy') === 'true' || safeQueryAll(card, spinnerSel).some(visible)) {
            return true;
        }
        if (hasDoneMarker(card)) continue;
        const txt = normalizeProbeText(card.innerText || card.getAttribute?.('aria-label') || '', 300);
        if (runningRe.test(txt) && !completedRe.test(txt)) return true;
    }
    return false;
}

function replyFingerprint(text) {
    let hash = 0x811c9dc5;
    for (let i = 0; i < text.length; i++) {
        hash = Math.imul(hash ^ text.charCodeAt(i), 0x01000193);
    }
    return hash >>> 0;
}

function detectConnectingApp(document, isVisible) {
    const turns = 'model-response,[data-test-id*="model-response"]';
    const excluded = 'user-query,[data-test-id="user-query"],input-area-v2,.input-area-container,[contenteditable="true"],code,pre,textarea,[hidden],[aria-hidden="true"],[inert],bard-sidenav,side-navigation-content,nav,[role="navigation"]';
    const prose = 'message-content,.model-response-text,[data-test-id="message-content"]';
    const statusContainers = 'tool-use,extension-processing,model-thoughts,thinking-process,[role="status"],[data-test-id*="tool"],[data-test-id*="status"],[data-test-id*="connect"],.tool-call,.processing-state,.status-text';
    const connectRe = /^(?:[a-z][a-z0-9_]*\s+)?(?:connecting to|(?:正在)?(?:连接|連線)(?:到|至)?)\s+@?([a-z0-9\p{Script=Han}][\w .+-]{0,62}?)(?:\s*(?:\.{1,3}|…))?$/iu;

    const allTurns = safeQueryAll(document, turns)
        .filter(el => el && !el.closest?.(excluded));
    const scope = allTurns.length > 0 ? allTurns[allTurns.length - 1] : document;

    let matchedApp = null;
    const visit = (el, isRoot) => {
        if (!el || typeof el !== 'object') return;
        if (!isRoot) {
            if (el.closest?.(excluded)) return;
            const inProse = !!el.closest?.(prose);
            const inStatus = !!el.closest?.(statusContainers);
            if ((!inProse || inStatus) && isVisible(el)) {
                const rawValues = [
                    el.innerText,
                    el.getAttribute?.('aria-label') ?? null,
                ];
                for (const raw of rawValues) {
                    if (!raw) continue;
                    const cleaned = String(raw)
                        .normalize('NFKC')
                        .replace(/\p{Cf}/gu, '')
                        .replace(/\s+/g, ' ')
                        .trim();
                    if (!cleaned || cleaned.length > 96) continue;
                    const m = connectRe.exec(cleaned);
                    if (m && m[1]) {
                        matchedApp = m[1].trim();
                    }
                }
            }
        }
        for (const child of Array.from(el.children || [])) {
            visit(child, false);
        }
    };
    visit(scope, scope === document);
    return matchedApp;
}

function readReplyText(node) {
    const rendered = String(node?.innerText || '');
    const content = String(node?.textContent || '');
    if (!rendered.trim()) return content;
    for (const match of content.matchAll(/\[\[\[GL_RESULT_([a-zA-Z0-9_-]+)\]\]\]/g)) {
        const close = '[[[END_GL_RESULT_' + match[1] + ']]]';
        if (content.indexOf(close, match.index + match[0].length) >= 0 && !rendered.includes(close)) {
            return content;
        }
    }
    return rendered;
}

function collectReplyNodes(document, selectors) {
    for (const selector of selectors || []) {
        const nodes = safeQueryAll(document, selector)
            .filter(node => !!node && typeof node === 'object' && node.nodeType === 1);
        if (nodes.length > 0) return nodes;
    }
    return [];
}

function modelControlText(element) {
    if (!element || typeof element !== 'object') return '';
    const tag = String(element.tagName || '').toLowerCase();
    if (tag === 'style' || tag === 'script') return '';
    if (element.getAttribute?.('aria-hidden') === 'true' || element.hasAttribute?.('hidden')) {
        return '';
    }
    const children = element.childNodes?.length ? element.childNodes : element.children;
    if (children?.length) {
        const parts = [];
        for (const child of Array.from(children)) {
            if (!child || typeof child !== 'object') continue;
            if (child.nodeType === 3) {
                const text = String(child.textContent ?? child.nodeValue ?? '');
                if (text.trim()) parts.push(text);
            } else if (child.nodeType === 1 || child.nodeType === undefined) {
                const sub = modelControlText(child);
                if (sub) parts.push(sub);
            }
        }
        return parts.join(' ').normalize('NFKC').replace(/\s+/g, ' ').trim();
    }
    const raw = element.innerText || element.textContent || '';
    return String(raw).normalize('NFKC').replace(/\s+/g, ' ').trim();
}

function currentWebModel(document, pickerSelectors, optionSelectors, isVisible) {
    for (const selector of pickerSelectors || []) {
        for (const picker of safeQueryAll(document, selector)) {
            if (!isVisible(picker)) continue;
            const aria = picker.getAttribute?.('aria-label') || '';
            const current = aria.match(/\bcurrently\s+(.+)$/i);
            if (current?.[1]?.trim()) {
                return current[1].normalize('NFKC').replace(/\s+/g, ' ').trim();
            }
            for (const optionSelector of optionSelectors || []) {
                for (const option of safeQueryAll(document, optionSelector)) {
                    if (!isVisible(option)) continue;
                    const selected = option.getAttribute?.('aria-selected') === 'true'
                        || option.getAttribute?.('aria-checked') === 'true';
                    if (!selected) continue;
                    const label = modelControlText(option);
                    if (label) return label;
                }
            }
            const label = modelControlText(picker);
            if (label) return label;
        }
    }
    return null;
}

function modeControlLabel(el) {
    const values = [el.innerText, el.getAttribute?.('aria-label'), el.getAttribute?.('title'), el.getAttribute?.('data-mode')];
    const normalizedValues = values
        .filter(Boolean)
        .map(v => String(v).normalize('NFKC').replace(/[\u200B-\u200D\uFEFF]/g, '').trim())
        .filter(Boolean);
    for (const raw of normalizedValues) {
        const full = raw.replace(/\s+/g, ' ').toLowerCase();
        if (/\b(?:new chat|temporary chat)\b/.test(full)) return null;
    }
    const modeRe = /^(?:(?:switch to|select|use) )?(chat|task)(?: mode)?$/i;
    const badgeRe = /^(?:\(?beta\)?|\(?new\)?|\(?preview\)?|\(?experimental\)?|labs)$/i;
    const singleLineRe = /^(?:[a-z]+_[a-z0-9_]+ )?(?:(?:switch to|select|use) )?(chat|task)(?: mode)?(?: (?:\(?beta\)?|\(?new\)?|\(?preview\)?|\(?experimental\)?|labs))?$/i;
    for (const raw of normalizedValues) {
        const full = raw.replace(/\s+/g, ' ');
        const fullMatch = singleLineRe.exec(full);
        if (fullMatch) return fullMatch[1].toLowerCase();
        const lines = raw.split(/\r?\n/).map(line => line.trim()).filter(Boolean);
        if (lines.length > 1 && lines.length <= 4) {
            let foundMode = null;
            let valid = true;
            for (const line of lines) {
                const m = modeRe.exec(line);
                if (m) {
                    if (foundMode && foundMode !== m[1].toLowerCase()) { valid = false; break; }
                    foundMode = m[1].toLowerCase();
                    continue;
                }
                if (badgeRe.test(line)) continue;
                // Material icon ligatures are strictly lowercase single tokens (e.g. spark, auto_awesome).
                if (/^[a-z][a-z0-9_]*$/.test(line)) continue;
                valid = false;
                break;
            }
            if (valid && foundMode) return foundMode;
        }
    }
    const testId = el.getAttribute?.('data-test-id') || '';
    if (/mode/i.test(testId)) {
        const tokens = testId.toLowerCase().match(/[a-z0-9]+/g) || [];
        if (tokens.includes('task')) return 'task';
        if (tokens.includes('chat')) return 'chat';
    }
    return null;
}

function isModeControlActive(el) {
    const active = node => {
        if (!node) return false;
        const current = node.getAttribute?.('aria-current');
        if (node.getAttribute?.('aria-pressed') === 'true'
            || node.getAttribute?.('aria-selected') === 'true'
            || (current && current !== 'false')) return true;
        return String(node.className?.baseVal ?? node.className ?? '')
            .split(/\s+/).some(token => /^(selected|active|checked|is-selected|is-active)$/i.test(token));
    };
    return active(el) || active(el.parentElement);
}

function findModeControls(selectors, input) {
    const candidates = new Map();
    for (const selector of selectors || []) {
        for (const el of safeQueryAll(document, selector)) candidates.set(el, true);
    }
    const semanticSelectors = ['button', '[role="button"]', '[role="tab"]', '[role="menuitemradio"]', '[role="menuitem"]', '[role="option"]'];
    for (const selector of semanticSelectors) {
        for (const el of safeQueryAll(document, selector)) if (!candidates.has(el)) candidates.set(el, false);
    }
    const inputAncestors = new Set();
    for (let node = input, depth = 0; node && depth < 10; node = node.parentElement, depth++) inputAncestors.add(node);
    const inputMain = input?.closest?.('main,[role="main"]') || null;
    const controls = [...candidates].flatMap(([el, customSelector]) => {
        const tag = el.tagName?.toLowerCase();
        const role = el.getAttribute?.('role');
        const actionable = customSelector || tag === 'button' || ['button', 'tab', 'menuitemradio', 'menuitem', 'option'].includes(role);
        if (!actionable || !isVis(el) || el.closest?.('bard-sidenav,side-navigation-content,nav,[role="navigation"],user-query,message-content,model-response,conversation-list,[data-test-id="all-conversations"]')) return [];
        if (el.disabled || el.hasAttribute?.('disabled') || el.getAttribute?.('aria-disabled') === 'true') return [];
        const style = getComputedStyle(el);
        if (style.pointerEvents === 'none' || style.opacity === '0') return [];
        const mode = modeControlLabel(el);
        if (!mode) return [];
        let sameInputRegion = false;
        for (let node = el, depth = 0; node && depth < 10; node = node.parentElement, depth++) {
            if (inputAncestors.has(node)) { sameInputRegion = true; break; }
        }
        const sameMain = !!inputMain && el.closest?.('main,[role="main"]') === inputMain;
        return [{ el, mode, active: isModeControlActive(el), sameInputRegion, sameMain, fallbackPair: false }];
    });
    const hasScoped = controls.some(c => c.sameInputRegion || c.sameMain);
    if (!hasScoped) {
        const hasChat = controls.some(c => c.mode === 'chat');
        const hasTask = controls.some(c => c.mode === 'task');
        if (hasChat && hasTask) {
            for (const c of controls) c.fallbackPair = true;
        }
    }
    return controls.sort((a, b) => Number(b.sameInputRegion) - Number(a.sameInputRegion)
        || Number(b.sameMain) - Number(a.sameMain)
        || Number(b.fallbackPair) - Number(a.fallbackPair));
}
