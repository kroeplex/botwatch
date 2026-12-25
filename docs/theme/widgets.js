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
    const output = el("output");
    const input = el("input", { type: "range", min, max, step, value, "aria-label": label.trim() });
    const show = () => {
        output.textContent = format(Number(input.value));
        input.setAttribute("aria-valuetext", output.textContent);
    };
    input.addEventListener("input", () => { show(); onChange(); });
    show();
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

    const times = el("input", { type: "text", inputmode: "numeric" });
    times.addEventListener("input", () => {
        const typed = (times.value.match(/\d+/g) ?? []).map(Number).filter((time) => time < until);
        events = [...new Set(typed)].sort((a, b) => a - b);
        draw();
    });
    const picture = el("svg", { viewBox: "0 -6 480 150", class: "timeline", "aria-hidden": "true" });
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
        const label = (text, at, y, anchor = "start") => shapes.push(el("text", { x: at, y, "text-anchor": anchor }, text));
        const key = (kind, text, at, y) => {
            shapes.push(el("rect", { x: at, y: y - 10, width: 11, height: 11, rx: 3, class: kind }));
            label(text, at + 16, y);
        };
        label("events: tap or click to add or remove", left, 12);
        shapes.push(el("path", { d: `M${left} 28H${right}`, class: "axis" }));
        for (const time of [0, 30, 60, 90, 120]) {
            shapes.push(el("path", { d: `M${x(time)} 28v5`, class: "axis" }));
            label(seconds(time), x(time), 49, { 0: "start", 120: "end" }[time] ?? "middle");
        }
        label("botwatch", left, 74);
        key("waiting", "waiting", 128, 74);
        key("lingering", "lingering", 226, 74);
        label("agent", left, 119);
        key("working", "working", 128, 119);
        for (const run of runs) {
            bar(run.start, run.first ?? run.end, 80, 16, "waiting");
            if (run.first === null) continue;
            bar(run.first, run.end, 80, 16, "lingering");
            bar(run.end, run.end + work.value, 125, 12, "working");
        }
        for (const time of events) shapes.push(el("circle", { cx: x(time), cy: 28, r: 5, class: "event" }));
        picture.replaceChildren(...shapes);
        if (document.activeElement !== times) times.value = events.join(" ");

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
        const reach = (12 / box.width) * until; // 12 pixels, so that a finger can hit a dot
        const near = events.find((other) => Math.abs(other - time) <= reach);
        events = near === undefined ? [...events, time] : events.filter((other) => other !== near);
        events.sort((a, b) => a - b);
        draw();
    });

    root.append(
        el("p", { class: "widget-title" }, "Try it: two minutes of a loop"),
        picture,
        el("div", { class: "controls" }, quietTimeout.node, linger.node, work.node,
            el("label", {}, el("span", {}, "events, in seconds"), times)),
        summary,
    );
    draw();
}

function mountCost(root) {
    const count = (value) => value.toLocaleString("en", { notation: "compact", maximumSignificantDigits: 3 });
    const context = slider("tokens in context ", { min: 10000, max: 500000, step: 10000, value: 100000, format: count }, draw);
    const interval = slider("polls every ", { min: 1, max: 60, step: 1, value: 5, format: (value) => `${value} min` }, draw);
    const events = slider("useful wakes ", { min: 0, max: 100, step: 1, value: 20, format: (value) => `${value} a day` }, draw);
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
