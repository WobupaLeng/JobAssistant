"""抓取参数模型。刻意没有停止标志类（sidecar 用回调 + threading.Event）与抓取器基类（只有一个平台）。

筛选值全部是 Boss 官网编码，与 URL 参数一一对应，不做任何转译。
"""
from __future__ import annotations

from dataclasses import dataclass, field


@dataclass
class ScrapeConfig:
    """一次抓取任务的参数。

    薪资 / 经验 / 学历 / 规模 / 融资 都是**多选**：同一维度内多项是 OR 关系，
    Boss 的 URL 里对应重复键（salary=405&salary=406）。
    """

    keywords: list[str] = field(default_factory=list)

    city: str = "101020100"            # 上海
    salary: list[str] = field(default_factory=list)      # 403=3K以下 ... 418=70K以上
    experience: list[str] = field(default_factory=list)  # 101=应届 ... 107=10年以上
    degree: list[str] = field(default_factory=list)      # 202=大专 ... 209=初中及以下
    scale: list[str] = field(default_factory=list)       # 301=<20人 ... 306=10000+
    stage: list[str] = field(default_factory=list)       # 801=未融资 ... 808=不需要融资
    industry: list[str] = field(default_factory=list)
    job_type: str = ""                                   # 1901=全职 1902=兼职 1903=实习

    max_pages: int = 5                 # 无限滚动的批次数（每批约 15 张卡片）
    max_cards: int = 100               # 单次运行的卡片上限（滚动加载到此为止）
    daily_limit: int = 100             # 候选池上限（原始岗位条目数），与 max_cards 取小
    delay_min: float = 1.5             # 秒；反爬随机延时下限
    delay_max: float = 9.8             # 秒；随机延时上限（不许调小，调小只会触发风控）
