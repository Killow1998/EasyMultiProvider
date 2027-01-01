import {recapTrain} from './annual-recap-art.js';

export async function saveAnnualRecapTicket({year, label, title, range, metrics, coverage, source, streak}) {
  const canvas = document.createElement('canvas');
  canvas.width = 1200;
  canvas.height = 1500;
  const context = canvas.getContext('2d');
  const box = (x, y, width, height, color) => {
    context.fillStyle = color;
    context.fillRect(x, y, width, height);
  };
  const text = (value, x, y, size, {weight = 500, face = 'sans-serif', color = '#133b40', width = 1050} = {}) => {
    context.fillStyle = color;
    context.font = `${weight} ${size}px ${face}`;
    context.fillText(value, x, y, width);
  };
  const paint = context.createLinearGradient(0, 0, 0, 980);
  paint.addColorStop(0, '#7bcde8');
  paint.addColorStop(.76, '#ffe1b0');
  paint.addColorStop(1, '#e89864');
  box(0, 0, 1200, 1500, paint);
  context.fillStyle = '#fff7c9';
  context.beginPath();
  context.arc(961, 380, 135, 0, 2 * Math.PI);
  context.fill();
  ['#afbcaf', '#669b90', '#307675', '#144b51'].forEach((color, ridge) => {
    context.beginPath();
    context.moveTo(0, 820);
    for (let x = 0; x <= 1200; x += 7) {
      context.lineTo(x, 540 + ridge * 55 + Math.cos(x / 105 + ridge) * 57 + Math.sin(x / 24) * 5);
    }
    context.lineTo(1200, 820);
    context.fillStyle = color;
    context.fill();
  });
  box(0, 750, 1200, 750, '#0e3940');
  const train = new Image();
  train.src = 'data:image/svg+xml;charset=utf-8,' + encodeURIComponent(
    `<svg xmlns="http://www.w3.org/2000/svg" width="1200" height="84" viewBox="-4 -28 1200 84">${recapTrain(false)}</svg>`);
  await train.decode();
  context.drawImage(train, 0, 666);
  box(0, 750, 1200, 5, '#efb275');
  text(`EMP   /   ${year}   ·   ${label}`, 72, 105, 34, {weight: 650});
  text(title, 66, 275, 88, {weight: 700, face: 'serif'});
  text(range, 74, 355, 28);
  box(55, 814, 1090, 590, '#fff8df');
  text(label, 108, 921, 52, {weight: 700, face: 'serif'});
  text(year, 966, 922, 38, {weight: 700, face: 'monospace'});
  const columnWidth = 1000 / metrics.length;
  metrics.forEach(([value, heading], index) => {
    const x = 106 + index * columnWidth;
    text(value, x, 1061, 62, {weight: 700, width: columnWidth - 28});
    text(heading, x, 1119, 31, {width: columnWidth - 28});
  });
  for (let x = 92; x < 1100; x += 24) box(x, 1180, 13, 3, '#a09f89');
  context.fillStyle = '#0e3940';
  for (const edge of [55, 1145]) {
    context.beginPath();
    context.arc(edge, 1181, 23, 0, Math.PI * 2);
    context.fill();
  }
  const offset = coverage.length * 23;
  text(streak, 107, 1306 - offset, 36, {weight: 650, width: 640});
  for (let i = 0; i < 8; i++) {
    const x = 820 + 34 * i;
    for (const [start, width] of [[0, 4], [7, 2], [13, 7], [24, 3], [29, 2]]) {
      box(x + start, 1260 - offset, width, 56, '#133b40');
    }
  }
  coverage.forEach((note, index) => text(note, 107, 1366 - offset + index * 48, 29, {width: 990}));
  text(source, 72, 1465, 27, {color: '#fff8df'});

  const blob = await new Promise(resolve => canvas.toBlob(resolve, 'image/png'));
  if (!blob) throw new Error('Missing ticket image');
  const link = document.createElement('a');
  link.href = URL.createObjectURL(blob);
  link.download = `EMP-${year}-ticket.png`;
  link.click();
  setTimeout(() => URL.revokeObjectURL(link.href), 5000);
}
