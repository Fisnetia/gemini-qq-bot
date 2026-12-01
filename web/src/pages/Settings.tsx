import { useEffect, useState } from "react";
import { apiGet, apiSend, type ModelOption, type Settings as SettingsData } from "../api";
import { ErrorBox, Loading, Notice, useFetch } from "../ui";

export default function Settings() {
  const { data, error, loading, reload } = useFetch(() =>
    apiGet<SettingsData>("/settings"),
  );
  const models = useFetch(() =>
    apiGet<{ models: ModelOption[] }>("/settings/engine/models"),
  );
  const [notice, setNotice] = useState<string | null>(null);

  // main session engine
  const [mainModel, setMainModel] = useState("");
  const [mainEffort, setMainEffort] = useState("low");

  // runtime switches
  const [rotation, setRotation] = useState(true);
  const [degradation, setDegradation] = useState(true);

  useEffect(() => {
    if (!data) return;
    setMainModel(data.engine.model);
    setMainEffort(data.engine.effort);
    setRotation(data.runtime.session_rotation_enabled);
    setDegradation(data.runtime.quota_degradation_enabled);
  }, [data]);

  if (loading) return <Loading />;
  if (error) return <ErrorBox message={error} />;

  const modelOptions = models.data?.models ?? [];
  const modelListed = modelOptions.some((m) => m.id === mainModel);

  async function saveEngine() {
    try {
      await apiSend("PUT", "/settings/engine", { model: mainModel, effort: mainEffort });
      setNotice("已保存。会话下次启动时生效；要立刻生效，请到群管理重置对应会话。");
      await reload();
    } catch {
      setNotice("保存失败：这个模型可能不支持所选思考强度，请改选“模型默认”。");
    }
  }

  async function saveRuntime() {
    try {
      await apiSend("PUT", "/settings/runtime", {
        session_rotation_enabled: rotation,
        quota_degradation_enabled: degradation,
      });
      setNotice("运行开关已保存并生效。");
      await reload();
    } catch {
      setNotice("保存失败。");
    }
  }

  return (
    <div>
      <section className="card" aria-labelledby="s-engine">
        <h2 id="s-engine">主模型</h2>
        <p className="muted">
          这里决定群聊和私聊会话用的模型与思考强度。更强的模型或更高的强度通常
          消耗更多额度，也可能回复更慢。Claude 和 GPT-OSS 不能调强度，要选“模型默认”。
          记忆整理用的辅助会话不受这里影响。
        </p>
        <label className="field">
          <span>主模型</span>
          <select value={mainModel} onChange={(e) => setMainModel(e.target.value)}>
            {!modelListed && <option value={mainModel}>{mainModel}</option>}
            {modelOptions.map((m) => (
              <option key={m.id} value={m.id}>
                {m.label}（{m.id}）
              </option>
            ))}
          </select>
        </label>
        <label className="field">
          <span>思考强度</span>
          <select value={mainEffort} onChange={(e) => setMainEffort(e.target.value)}>
            <option value="">模型默认</option>
            <option value="low">low</option>
            <option value="medium">medium</option>
            <option value="high">high</option>
          </select>
        </label>
        <div className="actions">
          <button type="button" onClick={() => void saveEngine()}>
            保存主模型
          </button>
        </div>
      </section>

      <section className="card" aria-labelledby="s-runtime">
        <h2 id="s-runtime">运行开关</h2>
        <label className="field inline">
          <input
            type="checkbox"
            checked={rotation}
            onChange={(e) => setRotation(e.target.checked)}
          />
          主会话自动轮换
        </label>
        <p className="muted">
          关掉后会话一直续用到达上限也不换新：省去轮换开销，但长会话可能逐渐漂移、
          上下文越来越旧。页面注明的代价即在此。
        </p>
        <label className="field inline">
          <input
            type="checkbox"
            checked={degradation}
            onChange={(e) => setDegradation(e.target.checked)}
          />
          按额度降级
        </label>
        <p className="muted">
          关掉后额度只显示、不干预：档位照常计算与上报（raw 档位），但不再压低
          每群的调用上限。额度真正耗尽时的行为不归这个开关管。
        </p>
        <div className="actions">
          <button type="button" onClick={() => void saveRuntime()}>
            保存运行开关
          </button>
        </div>
      </section>
      <Notice text={notice} />
    </div>
  );
}
