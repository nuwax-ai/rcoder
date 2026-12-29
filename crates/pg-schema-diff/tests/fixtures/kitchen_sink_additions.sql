-- 追加在 kitchen_sink.sql 上的“累加型”变更：名字都带括号/空格/分号，覆盖 emit 的引号处理。
ALTER TABLE "报告 (v2)"."表 (t)" ADD COLUMN "新列 (new)" numeric(10,2) DEFAULT 1.5;
CREATE INDEX "索引 (idx)" ON "报告 (v2)"."表 (t)" ("列 (c)") WHERE ("semi;colon" IS NOT NULL);
CREATE TABLE "报告 (v2)"."新表 (new)" (
    "外键 (fk)" integer,
    CONSTRAINT "值检查 (check)" CHECK ("外键 (fk)" > 0),
    CONSTRAINT "外键 引用" FOREIGN KEY ("外键 (fk)") REFERENCES "报告 (v2)"."表 (t)" ("列 (c)") ON DELETE CASCADE
);
ALTER TABLE public."客户 (customers)" ALTER COLUMN "客户 ID" SET START WITH 100;
ALTER TABLE public."计数 (counter)" ALTER COLUMN "编号" SET INCREMENT BY 2;
ALTER TABLE public."计数 (counter)" ALTER COLUMN "编号" SET MAXVALUE 200000;
ALTER TABLE public."订单 (orders)" ALTER COLUMN "备注 (note)" SET DEFAULT 'new (default); -- x';
