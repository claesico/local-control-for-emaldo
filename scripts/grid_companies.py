# SPDX-License-Identifier: GPL-3.0-only
"""Build app/static/grid_companies.json (Swedish and Finnish grid companies).

Inputs, downloaded by hand once a year:
  Ei: https://ei.se/om-oss/statistik-och-oppna-data/natavgifter---elnat
      "Hushållskunder" (elnätsföretagens elnätsavgifter, the last five years)
  Energiavirasto: https://energiavirasto.fi/sahkon-hintatilastot
      "Sähkön siirron verkonhaltijakohtaiset keskihinnat 2019 eteen päin"

Usage: python scripts/grid_companies.py HUSHALL.xlsx SIIRTO.xlsx app/static/grid_companies.json
(needs openpyxl)
"""
import sys, json, openpyxl, collections
se_path, fi_path, out = sys.argv[1:4]
num = lambda x: isinstance(x, (int, float))
ws = openpyxl.load_workbook(se_path, read_only=True, data_only=True).worksheets[0]
rows = list(ws.iter_rows(values_only=True))
years = rows[3]
recent = [c for c, y in enumerate(years) if y in (2026, 2025)]
# A company with no 2025/2026 figures at all has merged or gone. One that
# reports anything keeps all its named areas: some (Ellevio Stockholm) are
# priced in Ei's power-tariff file instead.
active = {r[1].strip() for r in rows[4:] if r[1] and any(num(r[c]) for c in recent)}
groups = collections.OrderedDict()
for r in rows[4:]:
    if not r[1] or r[1].strip() not in active:
        continue
    if not (r[2] or "").strip() and not any(num(r[c]) for c in recent):
        continue  # an unnamed leftover row of an active company
    key = (r[1].strip(), (r[2] or "").strip())
    fee, year = (r[38], 2026) if num(r[38]) else (r[39], 2025) if num(r[39]) else (None, None)
    g = groups.setdefault(key, {"fee": None, "year": None})
    if fee is not None and g["fee"] is None:
        g["fee"], g["year"] = fee, year
names = collections.Counter(k[0] for k in groups)
se = []
for (name, grp), g in groups.items():
    label = name + (" (" + grp + ")" if names[name] > 1 and grp else "")
    e = {"name": label}
    if g["fee"] is not None:
        e["ore_kwh"] = round(float(g["fee"]), 2)
        e["year"] = g["year"]
    se.append(e)
se.sort(key=lambda e: e["name"].casefold())
wb = openpyxl.load_workbook(fi_path, read_only=True, data_only=True)
ws = wb["2024_7"]
fi = sorted({r[1].strip() for i, r in enumerate(ws.iter_rows(values_only=True)) if i > 8 and r[1] and str(r[1]).strip()}, key=str.casefold)
doc = {
    "se": {"source": "Energimarknadsinspektionen (Ei), elnätsföretagens elnätsavgifter för hushållskunder 2022-2026; fee = rörlig avgift, villa 16 A 5 000 kWh/år, öre/kWh excl. VAT",
           "companies": se},
    "fi": {"source": "Energiavirasto, sähkön siirron verkonhaltijakohtaiset keskihinnat, 2024/7 (newest month published); names only",
           "companies": [{"name": n} for n in fi]},
}
open(out, "w", encoding="utf-8", newline="\n").write(json.dumps(doc, ensure_ascii=False, indent=0))
print("se", len(se), "with fee", sum("ore_kwh" in e for e in se), "fi", len(fi))
print([e for e in se if "E.ON" in e["name"] or "Vattenfall" in e["name"] or "Ellevio" in e["name"]])
