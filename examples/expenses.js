// 每行：日期,分类,金额
function summarize(csv) {
  const sum = {};
  for (const line of csv.split(/\r?\n/).slice(1)) {
    const [, kind, money] = line.split(",");
    const n = parseFloat(money);
    if (kind && !isNaN(n)) sum[kind.trim()] = (sum[kind.trim()] || 0) + n;
  }
  const rows = Object.entries(sum).sort((a, b) => b[1] - a[1]);
  if (!rows.length) throw new Error("没有认出账单内容，需要“日期,分类,金额”三列");
  const total = rows.reduce((t, r) => t + r[1], 0);
  host.setList("rows", rows.map(([k, n]) => `${k}  ${n.toFixed(2)} 元`));
  host.setList("share", rows.map(([, n]) => n / rows[0][1]));
  host.set("title", `共 ${total.toFixed(2)} 元，${rows.length} 类`);
}
