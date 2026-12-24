let n = 0;
const t = setInterval(() => {
  n += 1;
  if (n > 8) clearInterval(t);
}, 100);
