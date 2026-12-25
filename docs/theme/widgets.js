// The guide's two interactive figures. A page marks where one goes with an empty
// `<div data-widget="…">`, which GitHub shows as nothing, so the text around it stands alone.

function el(name, attributes = {}, ...children) {
    const isSvg = ["svg", "rect", "circle", "path", "text", "g"].includes(name);
    const node = isSvg
        ? document.createElementNS("http://www.w3.org/2000/svg", name)
        : document.createElement(name);
    for (const [key, value] of Object.entries(attributes)) node.setAttribute(key, value);
    node.append(...children);
    return node;
}

function slider(label, { min, max, step, value, format }, onChange) {
    const output = el("output", {}, format(value));
    const input = el("input", { type: "range", min, max, step, value });
    input.addEventListener("input", () => {
        output.textContent = format(Number(input.value));
        onChange();
    });
    return {
        node: el("label", {}, el("span", {}, label, output), input),
        get value() { return Number(input.value); },
    };
}

// A loop of runs over two minutes: when each starts and ends, and what it prints.
function simulateRuns(events, { quietTimeout, linger, work, until }) {
    const runs = [];
    let start = 0;
    let handled = -1;
    while (start < until) {
        const next = events.find((time) => time > handled);
        const first = next === undefined ? Infinity : Math.max(next, start);
        const wakes = first <= start + quietTimeout;
        const end = wakes ? first + linger : start + quietTimeout;
        const printed = wakes ? events.filter((time) => time > handled && time <= end) : [];
        runs.push({ start, first: wakes ? first : null, end, printed });
        if (wakes) handled = end;
        start = end + (wakes ? work : 0);
    }
    return runs;
}

function mountRuns(root) {
    const until = 120;
    const [left, right] = [16, 464];
    const x = (time) => left + (Math.min(time, until) / until) * (right - left);
    const seconds = (value) => `${value}s`;
    let events = [22, 25, 29, 38, 84];

    const picture = el("svg", { viewBox: "0 -6 480 124", class: "timeline", "aria-hidden": "true" });
    const summary = el("ol", { "aria-live": "polite" });
    const quietTimeout = slider("quiet_timeout ", { min: 10, max: 60, step: 5, value: 40, format: seconds }, draw);
    const linger = slider("linger ", { min: 0, max: 20, step: 1, value: 5, format: seconds }, draw);
    const work = slider("agent works for ", { min: 2, max: 30, step: 1, value: 12, format: seconds }, draw);

    function draw() {
        const runs = simulateRuns(events, {
            quietTimeout: quietTimeout.value, linger: linger.value, work: work.value, until,
        });
        const shapes = [];
        const bar = (from, to, y, height, kind) => {
            if (from < until && to > from) {
                shapes.push(el("rect", { x: x(from), y, width: Math.max(x(to) - x(from) - 1, 1), height, rx: 3, class: kind }));
            }
        };
        const label = (text, y) => shapes.push(el("text", { x: left, y }, text));
        label("events: click to add or remove", 14);
        shapes.push(el("path", { d: `M${left} 30H${right}`, class: "axis" }));
        label("botwatch", 56);
        label("agent", 96);
        for (const run of runs) {
            bar(run.start, run.first ?? run.end, 62, 16, "waiting");
            if (run.first === null) continue;
            bar(run.first, run.end, 62, 16, "lingering");
            bar(run.end, run.end + work.value, 101, 12, "working");
        }
        for (const time of events) shapes.push(el("circle", { cx: x(time), cy: 30, r: 5, class: "event" }));
        picture.replaceChildren(...shapes);

        summary.replaceChildren(...runs.map(({ start, end, printed }) => {
            const count = printed.length;
            const late = printed.filter((time) => time < start).length;
            const text = count === 0
                ? `Nothing for ${quietTimeout.value}s. Exits at ${end}s, printing nothing.`
                : `Exits at ${end}s with ${count} event${count === 1 ? "" : "s"}, one wake`
                    + (late ? `. ${late} arrived while the agent worked.` : ".");
            return el("li", {}, end > until ? "Still waiting as the two minutes end." : text);
        }));
    }

    picture.addEventListener("click", (event) => {
        const box = picture.getBoundingClientRect();
        const at = ((event.clientX - box.left) / box.width) * 480;
        const time = Math.round(((at - left) / (right - left)) * until);
        if (time < 0 || time >= until) return;
        const near = events.find((other) => Math.abs(other - time) <= 2);
        events = near === undefined ? [...events, time] : events.filter((other) => other !== near);
        events.sort((a, b) => a - b);
        draw();
    });
    const random = el("button", { type: "button" }, "Surprise me");
    random.addEventListener("click", () => {
        events = Array.from({ length: 3 + Math.floor(Math.random() * 6) }, () => Math.floor(Math.random() * (until - 4)) + 2);
        events = [...new Set(events)].sort((a, b) => a - b);
        draw();
    });

    root.append(
        el("p", { class: "widget-title" }, "Try it: two minutes of a loop"),
        picture,
        el("div", { class: "controls" }, quietTimeout.node, linger.node, work.node, random),
        summary,
    );
    draw();
}

function mountCost(root) {
    const count = (value) => value.toLocaleString("en", { notation: "compact", maximumSignificantDigits: 3 });
    const context = slider("tokens in context ", { min: 10000, max: 500000, step: 10000, value: 100000, format: count }, draw);
    const interval = slider("polls every ", { min: 1, max: 60, step: 1, value: 5, format: (value) => `${value} min` }, draw);
    const events = slider("wakes with something to do ", { min: 0, max: 100, step: 1, value: 20, format: (value) => `${value} a day` }, draw);
    const rows = el("div", { class: "bars" });

    function draw() {
        const heartbeats = Math.round((24 * 60) / 55);
        const polling = Math.round((24 * 60) / interval.value);
        const waiting = events.value + heartbeats;
        const most = Math.max(polling, waiting);
        rows.replaceChildren(...[
            ["Polling", polling, "bad", ""],
            ["Waiting", waiting, "good", ` (${heartbeats} of them heartbeats, 55 minutes apart)`],
        ].map(([name, wakes, kind, note]) => el("div", {},
            el("span", {}, `${name}: ${count(wakes * context.value)} tokens a day, over ${wakes} wakes${note}`),
            el("div", { class: `bar ${kind}`, style: `width: ${Math.max((wakes / most) * 100, 0.5)}%` }),
        )));
    }

    root.append(
        el("p", { class: "widget-title" }, "Try your own numbers, before any cache discount"),
        el("div", { class: "controls" }, context.node, interval.node, events.node),
        rows,
    );
    draw();
}

const widgets = { runs: mountRuns, cost: mountCost };
for (const root of document.querySelectorAll("[data-widget]")) widgets[root.dataset.widget](root);
