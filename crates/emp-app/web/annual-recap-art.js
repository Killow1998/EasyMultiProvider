const repeated = (count, draw) => Array.from({length: count}, (_, index) => draw(index)).join('');
const group = (x, y, scale, body) => `<g transform="translate(${x} ${y}) scale(${scale})">${body}</g>`;
const path = (shape, color, attributes = '') => `<path d="${shape}" fill="${color}" ${attributes}/>`;
const line = (shape, color, width = 1) => path(shape, 'none', `stroke="${color}" stroke-width="${width}" stroke-linecap="round"`);
const rect = (x, y, width, height, color, radius = 0) => `<rect x="${x}" y="${y}" width="${width}" height="${height}" rx="${radius}" fill="${color}"/>`;
const disk = (x, y, radius, color) => `<circle cx="${x}" cy="${y}" r="${radius}" fill="${color}"/>`;
const tree = (x, y, scale, color) => group(x, y, scale,
  path('M-2 0v-18l-14 2 9-16-7 2 8-16-4 3 10-27 10 27-4-2 8 15-7-1 9 16-14-3v18Z', color));
const cloud = (x, y, scale) => `<g opacity=".47">${group(x, y, scale,
  path('M-110 0 Q-95 -5 -62 -5 Q-52 -27 -24 -22 Q-3 -67 35 -37 Q58 -42 64 -18 Q87 -19 98 -8 Q144 -8 159 -1 Z','var(--mist)') +
  rect(-47,7,119,3,'var(--mist)',3) + rect(-136,2,64,2,'var(--mist)',2))}</g>`;

export const recapMark = ['11111010001011110','10000011011010001','11110010101011110','10000010001010000','11111010001010000']
  .map((row, y) => repeated(row.length, x => row[x] === '1' ? disk(x * 5 + 2.5, y * 5 + 2.5, 2.05, 'currentColor') : '')).join('');

function drawCar(index, lit) {
  return group(index * 207, 0, 1,
    rect(0,2,205,51,'#143b47',7) + rect(2,0,202,44,'#f7ebc9',6) + rect(1,2,203,3,'#6d9585') +
    rect(2,28,202,8,'#1e918d') + rect(2,36,202,3,'#e7714e') +
    rect(42,-5,67,5,'#617878',2) + rect(139,-5,35,5,'#617878',2) +
    repeated(9, n => rect(11+n*21,9,16,15,lit ? '#ffcb6c' : '#294e60',2) + rect(13+n*21,10,5,13,'#ffe5b63a')) +
    repeated(2, n => rect(30+n*126,7,20,36,'#456668',2) + rect(31+n*126,8,18,34,'#e6dcb9') +
      rect(33+n*126,10,14,14,'#335967',1) + rect(40+n*126,8,1,33,'#617576') + rect(31+n*126,29,18,7,'#288e87')) +
    repeated(4, n => disk(28+[0,20,115,134][n],50,6,'#162f39')));
}

function drawLocomotive(lit) {
  return group(1035, 0, 1,
    rect(0,4,134,46,'#123945',8) + path('M0 4Q0 0 6 0H116Q129 1 136 14L153 32Q157 44 142 46H3Z','#fff3d2') +
    path('M110 6H126L145 27H112Z','#173e4b') + rect(0,28,150,8,'#239990') + rect(0,36,149,3,'#ed7245') +
    repeated(4, n => rect(9+n*23,8,18,16,lit ? '#ffbc64' : '#254a5a',2)) + rect(112,31,32,5,'#ffdd8b',2) +
    disk(146,32,3,'#fffcd0') + repeated(3, n => disk(27+n*41,50,6,'#162f39')));
}

export function recapTrain(lit) {
  return repeated(5, i => drawCar(i, lit)) + drawLocomotive(lit) + line('M822 0l-28 -12 24 -11h15l-28 11 21 12','#224857',2.7);
}

export function drawRecapLandscape(stage, scene) {
  const width = stage.clientWidth, height = stage.clientHeight;
  if (!width || !height) return;
  const narrow = width < 700;
  const sky = stage.querySelector('[data-recap-sky]'), land = stage.querySelector('[data-recap-land]');
  const text = stage.querySelector('[data-recap-story]');
  const textBottom = text.getBoundingClientRect().bottom - stage.getBoundingClientRect().top;
  let seed = 425 + scene * 109;
  const random = () => { seed = seed * 16807 % 2147483647; return seed / 2147483647; };
  const sunX = width * (narrow ? .806 : .762);
  const sunY = height * (narrow ? [.412,.423,.436,.462,.471,.514] : [.325,.32,.293,.34,.422,.286])[scene];
  const radius = narrow ? Math.min(49,width*.105) : Math.min(width*.081,height*.123);
  const stars = scene === 5 ? repeated(105, i => {
    const x = random()*width, y = random()*.61*height;
    return i % 9 ? disk(x,y,random()*1.3,'#ffeeaf') :
      group(x,y,.37+random()*.65,path('M0 -9 Q2 -1 7 0 Q1 1 0 9 Q-1 1 -7 0 Q-2 -1 0 -9','#fff5c3'));
  }) : '';
  const birds = repeated(6, i => group(
    sunX-(narrow ? 75 : 174)+[-52,5,33,64,104,124][i]*(narrow ? .55 : 1),
    (narrow ? Math.max(sunY+18,textBottom+47) : sunY)+[-26,-43,-51,-19,-32,-62][i]*(narrow ? .52 : 1),
    (.31+random()*.56)*(narrow ? .66 : 1), line('M-14 -4 Q-6 -7 0 1 Q4 -7 13 -9',scene === 5 ? '#ffd9bc' : '#244e59',2.2)));
  const snow = scene === 1 ? repeated(60, () => disk(random()*width,random()*height*.7,random()*2,'#ffffffa6')) : '';
  sky.setAttribute('viewBox', `0 0 ${width} ${height}`);
  sky.innerHTML = stars + disk(sunX,sunY,1.75*radius,'#fff9c319') + disk(sunX,sunY,1.32*radius,'#fff5ab32') +
    disk(sunX,sunY,radius,'var(--sun)') + `<g class="recap-clouds">
    ${cloud(width*.87,height*(narrow ? .464 : .395),narrow ? .46 : .99)}
    ${cloud(width*.52,height*(narrow ? .47 : .16),narrow ? .35 : .46)}
    ${cloud(width*.98,height*.15,.58)}${cloud(width*.09,height*.52,narrow ? .44 : .86)}
    </g>` + birds + snow;

  const viewWidth = Math.max(645, Math.min(1830, width / height * 820));
  const origin = (1600 - viewWidth) * .6;
  land.setAttribute('viewBox', `${origin} 0 ${viewWidth} 820`);
  const ridge = (y, amplitude, offset, color) => {
    let outline = 'M-450 619';
    for (let x = -450; x <= 1940; x += 15) {
      const elevation = amplitude*Math.sin(x/91+offset)+amplitude*.34*Math.cos(x/37-offset)-random()*6;
      outline += `L${x} ${y+elevation}`;
    }
    return path(`${outline}V646H-450Z`, color);
  };
  const mountain = group(narrow ? 1030 : 1110, narrow ? 482 : 448, 1,
    path('M-446 96L-323 22L-279 9L-215 -29L-198 -34L-119 -91L-88 -73L-23 -128L-6 -123L19 -137L109 -63L139 -60L228 -1L260 4L337 56L392 103Z','url(#recap-ridge)') +
    path('M19 -137L109 -63L139 -60L228 -1L260 4L319 45L121 -7L29 -83L40 -55L9 -72L7 -119L-6 -123Z','var(--m2)') +
    path('M-120 -91L-88 -73L-23 -128L-6 -123L19 -137L109 -63L60 -88L76 -68L42 -89L17 -119L-1 -100L-6 -91L-19 -97L-55 -54L-42 -84L-75 -61L-84 -48L-93 -58L-113 -76L-149 -56Z','var(--mist)') +
    path('M-23 -128L-52 -92L-64 -67L-50 -79L-58 -55L-10 -111L-6 -123Z','#cfdbdb99') +
    path('M-142 -27L-90 -63L-111 -23L-175 32L-120 -12L-146 26L-267 82Z','#ffffff1d'));
  const gradients = `<defs>
    <linearGradient id="recap-water" x2="0%" y2="100%"><stop stop-color="var(--sea)"/><stop offset=".8" stop-color="var(--m2)"/></linearGradient>
    <linearGradient id="recap-ridge" x2="0%" y2="100%"><stop stop-color="var(--m1)"/><stop offset="1" stop-color="var(--m2)"/></linearGradient>
    <pattern id="recap-grain" width="4" height="4" patternUnits="userSpaceOnUse"><circle cx="1" cy="1" r=".55" fill="#193e48" opacity=".18"/></pattern>
    </defs>`;
  const lakeside = ridge(490,28,scene*.2,'var(--m1)') + mountain + ridge(498,25,scene*.43+1.75,'var(--m2)') +
    rect(-400,525,2550,205,'url(#recap-water)') + repeated(146, i => {
      const y = 527 + random()*130;
      return rect(-160+random()*2000,y,10+random()*66,random()*2.1,i%2 ? '#ffffff44' : '#184c6220',1);
    }) + repeated(62, i => rect(origin+viewWidth*sunX/width+(random()-.5)*(70+i*4),526+i*1.3,5+random()*49,random()*2.5,'#ffe8a780',2)) +
    path('M-360 410Q-100 371 64 457T382 482 Q436 501 511 492L638 506L727 515L840 548L-360 548Z','var(--m3)') +
    path('M1900 393L1602 396L1500 450L1445 469L1400 466L1242 518L1118 532L1022 556L1900 556Z','var(--m3)') +
    repeated(90,i => tree(1244+random()*446,524-random()*8-(i%5),.16+random()*.59,'var(--m3)'));
  const houses = repeated(36, i => {
    const x = 50+i*19, y = 530+random()*9, roof = y-(10+random()*29);
    return rect(x,roof,19,y-roof,i%4 ? '#ffe0a6' : '#efac74') + path(`M${x-2} ${roof}l11 -9 12 9z`,'var(--hut)') +
      rect(x+4,roof+4,4,6,'#355867') + rect(x+11,roof+4,4,6,'#355867');
  });
  const village = `<g opacity="${scene === 5 ? .6 : .93}">${houses}</g>` + group(747,525,.64,
    path('M0 2L7 -103H18L28 2Z','#fff6d7') + rect(1,-104,24,14,'#be6243') + rect(5,-121,15,17,'#fbe9ba') +
    rect(7,-119,10,12,'#f4b548') + path('M0 -121L12 -133L25 -121Z','#b14733') + rect(9,-56,5,9,'#364f57') + rect(9,-84,5,9,'#364f57')) +
    repeated(60,i => tree(333+random()*478,546,.18+random()*.52,'#26555b')) +
    repeated(4,i => group(843+i*111,555+(i*13)%23,.43+random()*.41,
      path('M-13 0H14L10 6H-8Z','#28424f') + path('M0 -26V-2H-11Z','#fff7d5') + path('M2 -21V-2H10Z','#ffac78')));
  const bridge = repeated(13,i => group(-400+i*185,620,1,
    path('M0 0H186V178H166V92C166 -4 20 -4 20 92V178H0Z','#183c49') +
    path('M20 94C20 -4 166 -4 166 94C156 2 34 3 29 94V152H20Z','#517777'))) +
    rect(-380,610,2500,14,'#153745') + rect(-380,622,2500,5,'#527778') + rect(-380,607,2500,4,'#fab66e') +
    repeated(8,i => group(-315+310*i,610,1, rect(-3,-113,6,113,'#254451') + rect(-8,-110,38,3,'#254451') +
      line('M0 -96L26 -108M25 -106 Q184 -78 335 -106','#254451',1.55) + line('M0 -81H310','#254451',1.5) + rect(20,-114,4,8,'#254451')));
  const train = recapTrain(scene >= 4);
  const movingTrain = `<g class="recap-moving-train">${group(origin+viewWidth*(.691+scene*.036)-1191,551,1,train)}</g>`;
  const meadow = path('M-300 551L0 537Q270 591 392 679Q572 709 729 713Q980 639 1175 689Q1393 685 1643 566L1900 380V870H-300Z','#184747') +
    repeated(47,() => {
      const x = random()*2000-160;
      return tree(x,706-Math.max(0,Math.abs(x-855)-430)*.27,random()*.7+.12,'#174747');
    }) + path('M-300 651Q80 576 341 670T893 696Q1257 732 1757 602L1987 842H-300Z','#0d363b') +
    repeated(360,i => {
      const x = random()*1860-130, y = 698+random()*54-66*(Math.abs(x-800)/800)**2;
      const dx = random()*20-10, dy = random()*42;
      return line(`M${x} ${y}q0 -14 ${dx} ${-dy}`,i%2 ? '#418368' : '#2f6555',1.3) +
        disk(x+dx,y-dy,1.4+random()*2.5,random()>.68 ? '#f19363' : 'var(--bloom)');
    }) + repeated(18,i => tree(i<9 ? i*41-90 : 1690-(i-9)*38,691,random()*1.63+.67,'#11373a')) +
    rect(-400,0,2600,900,'url(#recap-grain)');
  land.innerHTML = gradients + lakeside + village + bridge + movingTrain + meadow;
}
