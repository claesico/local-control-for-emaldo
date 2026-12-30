# SPDX-License-Identifier: GPL-3.0-only
"""Generate synthetic quarter-hour observations for both Rust replay tests."""
import csv
import sys
import time


def curve(total, center, width):
    weights = [max(0, width - abs(i - center)) for i in range(96)]
    values = [total * w // sum(weights) for w in weights]
    values[center] += total - sum(values)
    return values


def generate(path):
    # Use a recent complete UTC day inside the rolling history window.
    start = (int(time.time()) // 86400 - 2) * 86400
    with open(path, "x", newline="", encoding="ascii") as output:
        writer = csv.writer(output)
        writer.writerow("start_s sma_Wh huawei_Wh pv_Wh net_proxy_Wh house_proxy_Wh end_assumed".split())
        # Match the regression test's two energy totals, not any measured curve.
        for i, (a, b) in enumerate(zip(curve(1553, 43, 14), curve(2990, 49, 16))):
            house = 115 + i % 7 * 5 + 300 * (i in range(68, 76))
            writer.writerow([start + 900*i, a, b, a+b, house-a-b, house, i == 95])


if __name__ == "__main__":
    generate(sys.argv[1])
