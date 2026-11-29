// The Weftra hero demo: a small flow on a canvas. Drag the nodes; Send runs a scripted animation of a
// flow run (the timings and the reply are illustrative, which the window says).

const $ = (id) => document.getElementById(id);
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const cv = $('cv');
const wires = $('wires');
const nodes = Object.fromEntries([...cv.querySelectorAll('.node')].map((n) => [n.dataset.id, n]));
const links = [
	['in', 'kb'],
	['in', 'agent'],
	['kb', 'agent'],
	['agent', 'out'],
];
const layout = { in: [0, 0.45], kb: [0.36, 0.08], agent: [0.68, 0.45], out: [1, 0.85] };

function drawWires() {
	const c = cv.getBoundingClientRect();
	const port = (n, out) => {
		const r = n.getBoundingClientRect();
		return { x: (out ? r.right : r.left) - c.left, y: r.top + r.height / 2 - c.top };
	};
	wires.innerHTML = links
		.map(([a, b]) => {
			const p = port(nodes[a], true);
			const q = port(nodes[b], false);
			const d = Math.max(40, Math.abs(q.x - p.x) / 2);
			return `<path class="wire" data-l="${a}-${b}" d="M${p.x},${p.y} C${p.x + d},${p.y} ${q.x - d},${q.y} ${q.x},${q.y}"/>`;
		})
		.join('');
}
function place() {
	const W = cv.clientWidth;
	const H = cv.clientHeight;
	for (const [id, [fx, fy]] of Object.entries(layout)) {
		const n = nodes[id];
		n.style.left = `${14 + fx * (W - n.offsetWidth - 28)}px`;
		n.style.top = `${14 + fy * (H - n.offsetHeight - 28)}px`;
	}
	drawWires();
}
place();
addEventListener('resize', place);
document.fonts.ready.then(place);

let drag = null;
cv.addEventListener('pointerdown', (e) => {
	const n = e.target.closest('.node');
	if (!n) return;
	const r = n.getBoundingClientRect();
	drag = { n, dx: e.clientX - r.left, dy: e.clientY - r.top };
	n.setPointerCapture(e.pointerId);
});
cv.addEventListener('pointermove', (e) => {
	if (!drag) return;
	const c = cv.getBoundingClientRect();
	drag.n.style.left = `${Math.min(Math.max(e.clientX - c.left - drag.dx, 4), c.width - drag.n.offsetWidth - 4)}px`;
	drag.n.style.top = `${Math.min(Math.max(e.clientY - c.top - drag.dy, 4), c.height - drag.n.offsetHeight - 4)}px`;
	drawWires();
});
cv.addEventListener('pointerup', () => (drag = null));

let busy = false;
async function run() {
	if (busy) return;
	busy = true;
	$('run').disabled = true;
	const q = $('q').value.trim() || 'Hello';
	const chat = $('chat');
	chat.innerHTML = '<div class="bub u"></div>';
	chat.firstChild.textContent = q;
	const chip = (id) => nodes[id].querySelector('.chip');
	const wire = (a, b) => wires.querySelector(`[data-l="${a}-${b}"]`);
	for (const k of Object.keys(nodes)) {
		chip(k).className = 'chip';
		chip(k).textContent = 'queued';
	}
	wires.querySelectorAll('.wire').forEach((w) => w.setAttribute('class', 'wire'));
	const step = async (id, ms, label, ins) => {
		ins.forEach(([a, b]) => wire(a, b).setAttribute('class', 'wire on'));
		nodes[id].classList.add('busy');
		chip(id).className = 'chip busy';
		chip(id).textContent = 'running';
		await sleep(ms);
		ins.forEach(([a, b]) => wire(a, b).setAttribute('class', 'wire done'));
		nodes[id].classList.remove('busy');
		chip(id).className = 'chip ok';
		chip(id).textContent = `✓ ${label}`;
	};
	await step('in', 250, '0.3 ms', []);
	await step('kb', 800, '41 ms', [['in', 'kb']]);
	await step('agent', 1300, '1.12 s', [
		['in', 'agent'],
		['kb', 'agent'],
	]);
	await step('out', 250, '0.2 ms', [['agent', 'out']]);
	const a = document.createElement('div');
	a.className = 'bub a';
	chat.appendChild(a);
	const text = /password/i.test(q)
		? 'Open Settings, choose Security and press "Reset password". The emailed link works for 30 minutes. Source: Help, Account access.'
		: 'The help articles cover this under Settings. Here are the steps, with the source linked.';
	for (let i = 0; i <= text.length; i += 3) {
		a.textContent = text.slice(0, i);
		await sleep(12);
	}
	$('tot').textContent = 'demo · run took 1.16 s';
	$('run').disabled = false;
	busy = false;
}
$('run').addEventListener('click', run);
$('form').addEventListener('submit', (e) => {
	e.preventDefault();
	run();
});
