# Стратегия хранения настроек IskIn

Дата: 2026-07-16
Статус: принято (D5 — hybrid, 2026-07-16, см. ../process/decisions.md)

## Постановка задачи

IskIn нуждается в хранилище настроек, загружаемом один раз при старте из JSON-файла. Настройки включают:

| Категория | Поля | Потребители |
|---|---|---|
| LLM-настройки по слоям | `model_name`, `thinking_level`, `temperature` для каждой роли: `ingress`, `selector`, `core_transition`, `recorder`, `monitor` | `iskin_ingress`, `iskin_selector`, `iskin_core`, `iskin_recorder`, `iskin_llm` |
| Пути | `workspace_root`, `memory_path`, `prompts_dir` | `iskin_memory`, `iskin_env`, `iskin_selector` |
| Лимиты | `max_context_facts`, `max_response_tokens` | `iskin_selector`, `iskin_llm` |

**Жёсткое ограничение:** настройки иммутабельны на время жизни процесса. Загружаются один раз из JSON, никогда не мутируют.

### Конфигурационный файл (ожидаемая структура)

```json
{
  "workspace": {
    "root": "/home/node/.iskin",
    "memory_path": "memory",
    "prompts_dir": "prompts"
  },
  "layers": {
    "ingress":      { "model": "deepseek-v4-pro", "thinking": "auto", "temperature": 0.3 },
    "selector":     { "model": "deepseek-v4-pro", "thinking": "off",  "temperature": 0.1 },
    "core":         { "model": "deepseek-v4-pro", "thinking": "high", "temperature": 0.4 },
    "recorder":     { "model": "deepseek-v4-pro", "thinking": "off",  "temperature": 0.2 },
    "monitor":      { "model": "deepseek-flash",   "thinking": "off",  "temperature": 0.0 }
  },
  "limits": {
    "max_context_facts": 50,
    "max_response_tokens": 4096
  }
}
```

**Ключевое наблюдение:** `monitor` использует `deepseek-flash` — дешёвую быструю модель, в то время как `core` использует `deepseek-v4-pro` с `thinking: "high"`. Разные слои системы имеют *разные LLM-настройки*. Это не просто «настройки по умолчанию» — это *per-role конфигурация*, критичная для архитектуры параллельных потоков (L5, L6).

---

## Три кандидата

### Вариант A: Глобальный синглтон

```rust
// crates/iskin_config/src/lib.rs
use std::sync::LazyLock;
use iskin_types::config::Settings;

pub static SETTINGS: LazyLock<Settings> = LazyLock::new(|| {
    // Загрузка из JSON, panic при ошибке
    Settings::load_from_default_path()
        .expect("Failed to load config")
});

// Любой крейт использует:
use iskin_config::SETTINGS;
let model = &SETTINGS.layers.core.model;
```

**Как это выглядит в коде потребителя (iskin_llm):**

```rust
// crates/iskin_llm/src/lib.rs
use iskin_config::SETTINGS;

impl DeepSeekCaller {
    pub fn new() -> Self {
        // Настройки — неявная зависимость.
        // Тип LlmCaller не сообщает, что ему нужны настройки.
        Self { /* ... */ }
    }

    pub async fn call(&self, role: LayerRole, prompt: &str) -> Result<String> {
        let layer = SETTINGS.layers.get(role);  // Неявное чтение глобального состояния
        // ...
    }
}
```

### Вариант B: Чистый dependency injection

```rust
// crates/iskin_types/src/config.rs — только определение структуры
#[derive(Debug, Clone, serde::Deserialize)]
pub struct Settings { /* ... */ }

// crates/iskin/src/main.rs
fn main() {
    let config_path = std::env::args().nth(1)
        .unwrap_or_else(|| "config.json".into());
    let settings = Settings::load(&config_path)
        .expect("Failed to load config");
    let settings = Arc::new(settings);

    let core = iskin_core::Core::new(settings.clone());
    core.run().await;
}

// crates/iskin_llm/src/lib.rs
use iskin_types::config::LayerSettings;

pub struct DeepSeekCaller {
    layer_settings: Arc<LayerSettings>,  // Явная зависимость
    // ...
}

impl DeepSeekCaller {
    pub fn new(layer_settings: Arc<LayerSettings>) -> Self {
        Self { layer_settings }
    }
}

// crates/iskin_core создаёт экземпляры для каждого слоя:
let ingress_llm = DeepSeekCaller::new(settings.layers.ingress.clone());
let core_llm    = DeepSeekCaller::new(settings.layers.core.clone());
let monitor_llm = DeepSeekCaller::new(settings.layers.monitor.clone());
```

### Вариант C: Гибрид

Инфраструктура (пути) — глобальный LazyLock. Поведенческие настройки (per-layer LLM) — dependency injection.

```rust
// crates/iskin_config/src/lib.rs — только инфраструктура
use std::sync::LazyLock;
use iskin_types::config::WorkspacePaths;

pub static PATHS: LazyLock<WorkspacePaths> = LazyLock::new(|| {
    // Загружается из того же config.json, но извлекается только секция workspace
    WorkspacePaths::load_from_default_path()
        .expect("Failed to load workspace paths")
});

// Пути доступны глобально — любой крейт может:
use iskin_config::PATHS;
let mem = std::fs::read_to_string(PATHS.memory_dir.join("snapshot.json"))?;

// ---

// crates/iskin_types/src/config.rs — поведенческие настройки
#[derive(Debug, Clone, serde::Deserialize)]
pub struct LayerSettings {
    pub model: String,
    pub thinking: ThinkingLevel,
    pub temperature: f64,
}

#[derive(Debug, Clone, serde::Deserialize)]
pub struct AllLayerSettings {
    pub ingress: LayerSettings,
    pub selector: LayerSettings,
    pub core: LayerSettings,
    pub recorder: LayerSettings,
    pub monitor: LayerSettings,
}

// crates/iskin_llm/src/lib.rs — получает LayerSettings через конструктор
pub struct DeepSeekCaller {
    settings: Arc<LayerSettings>,  // Явная зависимость
    // ...
}

// Но iskin_memory может использовать глобальный PATHS — ему не нужны LLM-настройки:
use iskin_config::PATHS;

pub struct FactStore {
    data_dir: PathBuf,  // ← всё ещё явно, но значение берётся из PATHS
    // ...
}

impl FactStore {
    pub fn new() -> Self {
        Self { data_dir: PATHS.memory_dir.clone() }
    }
}
```

---

## 1. Влияние на тестирование

### Ключевой факт: иммутабельность устраняет классическую боль синглтонов

Классические проблемы синглтонов в тестах:
- **Глобальное мутабельное состояние** → тесты влияют друг на друга
- **setUp/tearDown гонки** → один тест меняет состояние, другой видит чужое
- **Параллельные тесты ломают друг друга** → классика: `TEST(ConfigTest, ...) { Config::set("key", "value"); ... }`

В нашем случае: настройки **не мутируют**. Это только чтение. Проблема грязного состояния исчезает. Но остаются:

### Параллельные тесты в Rust

`cargo test` по умолчанию запускает тесты параллельно в одном процессе. Все тесты разделяют адресное пространство — а значит, и все статические переменные.

**Вариант A (глобальный синглтон):**

```rust
// Тест проверяет поведение iskin_llm с разными настройками:
#[cfg(test)]
mod tests {
    use iskin_config::SETTINGS;

    #[test]
    fn test_with_default_model() {
        // SETTINGS уже загружен (LazyLock инициализирован при первом обращении
        // в одном из предыдущих тестов или в этом). Значение фиксировано.
        let caller = DeepSeekCaller::new();
        // caller использует SETTINGS.layers.core.model
        // OK — это всегда одно и то же значение
    }
}
```

**Реальная проблема варианта A — не гонки, а невозможность протестировать с разными значениями.** Если тест хочет проверить: «правильно ли `iskin_llm` форматирует запрос при `temperature = 0.0` vs `temperature = 1.0`?» — глобальный синглтон даёт только одно значение. Обходные пути:

```rust
// Обход: env var override
// iskin_config::SETTINGS читает ISKIN_LAYER_TEMPERATURE, если переменная установлена
// Тогда тест делает:
#[test]
fn test_temperature_zero() {
    std::env::set_var("ISKIN_LAYER_TEMPERATURE", "0.0");
    // ... но cargo test параллельный! Другой тест может перетереть переменную.
}
```

**Env var overrides в параллельных тестах — гонка.** Даже с иммутабельностью.

```rust
// Обход: serial_test
use serial_test::serial;

#[test]
#[serial]  // Запускается только один за раз
fn test_temperature_zero() { /* ... */ }
```

Работает, но убивает параллелизм тестов. Если таких тестов 20 — CI замедляется в 20 раз для этого модуля.

**Вариант B (dependency injection):**

```rust
#[test]
fn test_temperature_zero() {
    let settings = LayerSettings { temperature: 0.0, ..Default::default() };
    let caller = DeepSeekCaller::new(Arc::new(settings));
    let result = caller.format_prompt("test");
    // Проверяем результат — без глобального состояния, без env var
}

#[test]
fn test_temperature_one() {
    let settings = LayerSettings { temperature: 1.0, ..Default::default() };
    let caller = DeepSeekCaller::new(Arc::new(settings));
    // Эти два теста могут работать параллельно — никаких конфликтов
}
```

**Вариант C (гибрид):**

Инфраструктурная часть (пути) — те же проблемы, что и A, но мягче:
- Тесты `iskin_memory` могут хотеть временную директорию вместо `~/.iskin/memory`
- Решение: env var `ISKIN_WORKSPACE_ROOT` или метод `FactStore::new_with_path(path)` — последний фактически является DI для путей

Поведенческая часть — преимущества варианта B сохраняются полностью.

### Сводка по тестированию

| Критерий | A (синглтон) | B (DI) | C (гибрид) |
|---|---|---|---|
| Параллельные тесты без конфликтов | ✅ (только чтение) | ✅ | ✅ (поведение) / ⚠️ (пути) |
| Тестирование с разными значениями | ❌ нужны env var + serial | ✅ тривиально | ✅ (поведение) / ❌ (пути) |
| Тесты без бойлерплейта | ✅ минимум | ⚠️ нужно создавать Settings | ✅ для путей / ⚠️ для слоёв |
| Изоляция тестов | ❌ разделяют глобальное состояние | ✅ полностью изолированы | Смешанно |

**Вывод:** иммутабельность спасает синглтон от худших проблем, но *невозможность подставить другое значение* в тесте — реальная боль. Для путей это приемлемо (тесты и так работают с временными директориями через `tempfile`), для per-layer LLM-настроек — нет (тестирование форматирования промптов при разных temperature/model — разумный тест).

---

## 2. Параллельные потоки рассуждений (../process/vision.md, L5–L6)

### Что требует архитектура

```
                    ┌──────────────┐
                    │  Goal Decomp │
                    └──────┬───────┘
                           │
           ┌───────────────┼───────────────┐
           │               │               │
    ┌──────▼──────┐ ┌──────▼──────┐ ┌──────▼──────┐
    │ Stream 1    │ │ Stream 2    │ │ Stream 3    │
    │ deepseek-   │ │ deepseek-   │ │ deepseek-   │
    │ v4-pro      │ │ v4-pro      │ │ flash       │
    │ thinking:hi │ │ thinking:hi │ │ thinking:off│  ← разные модели!
    │ temp:0.4    │ │ temp:0.4    │ │ temp:0.0    │
    └──────┬──────┘ └──────┬──────┘ └──────┬──────┘
           │               │               │
    ┌──────▼──────┐ ┌──────▼──────┐ ┌──────▼──────┐
    │ Monitor 1   │ │ Monitor 2   │ │ Monitor 3   │
    │ deepseek-   │ │ deepseek-   │ │ deepseek-   │
    │ flash       │ │ flash       │ │ flash       │  ← все мониторы —
    │ temp:0.0    │ │ temp:0.0    │ │ temp:0.0    │     дешёвая модель
    └─────────────┘ └─────────────┘ └─────────────┘
```

**Критический вопрос:** может ли `Stream 3` (быстрая разведка) использовать `deepseek-flash`, в то время как `Stream 1` (основное рассуждение) использует `deepseek-v4-pro` с `thinking: "high"`?

### Вариант A: глобальный синглтон → блокирует

```rust
// iskin_llm не различает, для какого потока он вызван:
pub async fn call(&self, prompt: &str) -> Result<String> {
    let model = &SETTINGS.layers.core.model;  // всегда одно значение
    let temp  = SETTINGS.layers.core.temperature;
    // Stream 1, Stream 2, Stream 3 — все получают одинаковые настройки
    // ...
}
```

**Попытка обхода — параметр роли:**

```rust
pub async fn call(&self, role: LayerRole, prompt: &str) -> Result<String> {
    let layer = SETTINGS.layers.get(role);  // ingress/core/recorder/monitor
    // Но role — это слой системы (core/monitor), а не идентификатор потока.
    // Нельзя иметь core-поток с flash-моделью для разведки.
    // LayerRole::Core всегда возвращает SETTINGS.layers.core.
}
```

Вариант A **принципиально не поддерживает** per-stream вариацию настроек. Каждый слой имеет ровно один набор параметров. Чтобы Stream 3 использовал flash, он должен быть классифицирован как `LayerRole::Monitor`, но архитектурно он — `core` (он выполняет подцель, а не наблюдает).

### Вариант B: DI → поддерживает естественно

```rust
// iskin_core создаёт потоки с разными настройками:
let explorer_settings = Arc::new(LayerSettings {
    model: "deepseek-flash".into(),
    temperature: 0.7,  // высокая температура для креативной разведки
    thinking: ThinkingLevel::Off,
});
let main_settings = Arc::new(LayerSettings {
    model: "deepseek-v4-pro".into(),
    temperature: 0.4,
    thinking: ThinkingLevel::High,
});

let explorer_stream = ReasoningStream::spawn(
    sub_goal,
    context,
    explorer_settings,  // ← свои настройки
);

let main_stream = ReasoningStream::spawn(
    main_goal,
    context,
    main_settings,       // ← другие настройки
);
```

**Monitor LLM тоже получает свои настройки:**

```rust
let monitor_settings = Arc::new(LayerSettings {
    model: "deepseek-flash".into(),
    temperature: 0.0,
    thinking: ThinkingLevel::Off,
});

let monitor = Monitor::new(
    stream_id,
    monitor_settings,  // явно: монитор всегда на дешёвой модели
);
```

### Вариант C: гибрид → поддерживает на уровне поведенческих настроек

Вариант C идентичен B для LLM-настроек (они инжектируются) и A для путей (они глобальны). Пути действительно не варьируются между потоками — всем потокам нужен один и тот же `workspace_root`. Поэтому гибрид не теряет гибкости по сравнению с B в вопросе параллельных потоков.

### Сводка по потокам

| Критерий | A | B | C |
|---|---|---|---|
| Разные модели в разных потоках | ❌ невозможно без костылей | ✅ | ✅ |
| Разные температуры в разных потоках | ❌ | ✅ | ✅ |
| Разные thinking-уровни в разных потоках | ❌ | ✅ | ✅ |
| Per-stream мониторы на дешёвой модели | ❌ (только глобальный monitor) | ✅ | ✅ |
| Пути одинаковы для всех потоков | ✅ | ✅ | ✅ |

---

## 3. Соответствие архитектурным правилам

### Правила зависимости (W1–W5)

**W3: Dependency Direction — strictly downward, no cycles.**

Вариант A требует крейта `iskin_config` с глобальным статиком. Вопрос: куда он встаёт в графе зависимостей?

```
Вариант A:
  iskin → iskin_core → {ingress, selector, recorder, env, tools, llm, memory}
                        ↕ все зависят от iskin_config
                     → iskin_config → iskin_types
```

Это не цикл, направление соблюдено. Но *все* крейты зависят от `iskin_config`. Это легально по W3, но создаёт звезду зависимостей вокруг конфигурации — каждый крейт тянет за собой JSON-парсинг (serde_json), даже если ему нужен только `model_name` из настроек.

Вариант B: `Settings` живёт в `iskin_types` (W1: тип используется многими крейтами). Загрузка — в `iskin` (bin). Зависимости не меняются.

Вариант C: `WorkspacePaths` в `iskin_types`, `LayerSettings` в `iskin_types`. `iskin_config` содержит только статический `PATHS`, зависит от `iskin_types`. Крейты, которым нужны пути, зависят от `iskin_config`.

**W1: Type Placement.** `Settings`, `WorkspacePaths`, `LayerSettings` используются >1 крейтом → должны жить в `iskin_types`. Это верно для всех трёх вариантов.

**W4: Crate Boundaries.** `iskin_llm` — pure transport, не должен знать о фактах, целях и *почему* его вызвали. Глобальный синглтон с `SETTINGS.layers.core.model` не нарушает W4 формально (llm не знает о фактах), но нарушает дух: `iskin_llm` начинает принимать решения о том, *какую именно* модель использовать, вместо того чтобы получить настройки от вызывающего.

### Принцип P7: CFM (Code for the Maintainer)

> «Explicit types, clear module boundaries, no clever tricks that confuse an LLM with 8K context.»

Рассмотрим функцию, вызывающую LLM, в трёх вариантах:

```rust
// Вариант A: неявная зависимость
async fn analyze_goal(goal: &Goal) -> Result<Analysis> {
    let prompt = format_prompt(goal);
    let model = &SETTINGS.layers.core.model;  // ← откуда это? Не видно в сигнатуре
    let response = llm_call(model, &prompt).await?;
    parse_analysis(&response)
}
```

LLM, читающий эту функцию, видит использование `SETTINGS` без каких-либо подсказок в сигнатуре функции. Он не знает, что `analyze_goal` зависит от глобальной конфигурации. При рефакторинге он может переместить функцию в другой крейт, не осознавая, что тащит зависимость от `iskin_config`.

```rust
// Вариант B: явная зависимость
async fn analyze_goal(goal: &Goal, llm: &DeepSeekCaller) -> Result<Analysis> {
    let prompt = format_prompt(goal);
    let response = llm.call(&prompt).await?;  // ← llm пришёл из параметра
    parse_analysis(&response)
}
```

LLM видит: `analyze_goal` нуждается в `&DeepSeekCaller`. Он не может вызвать функцию без него. Зависимость очевидна из сигнатуры.

### Принцип P22: Modularity

> «An LLM can hold one module in its context window. If explaining one module requires referencing three others, the boundaries are wrong.»

Вариант A добавляет невидимую ссылку на `iskin_config` из любого модуля, использующего `SETTINGS`. Модуль `iskin_memory::store` технически зависит от `iskin_config`, но эта зависимость спрятана в теле функции. Для понимания модуля LLM должен знать о существовании `iskin_config` — пересечение границ, которое не отражено в `Cargo.toml` (ну, отражено, но читатель не смотрит в Cargo.toml каждой функции).

Вариант B делает зависимость видимой в точке вызова: `FactStore::new(settings.workspace_root.clone(), settings.limits.max_facts)`.

### Сводка по архитектурным правилам

| Правило | A (синглтон) | B (DI) | C (гибрид) |
|---|---|---|---|
| W1 (type placement) | ✅ Settings в iskin_types | ✅ Settings в iskin_types | ✅ Settings в iskin_types |
| W3 (dependency direction) | ✅ (iskin_config внизу) | ✅ (без доп. крейта) | ✅ (iskin_config только для путей) |
| W4 (crate boundaries) | ⚠️ llm знает «какую модель» | ✅ вызывающий решает | ✅ для LLM-части |
| P7 (CFM: explicit) | ❌ неявная зависимость | ✅ явная в сигнатуре | ✅ для LLM, ⚠️ для путей |
| P22 (modularity) | ⚠️ скрытая связность | ✅ границы видны | Смешанно |
| P4 (SOLID: DIP) | ❌ зависит от конкретного статика | ✅ зависит от абстракции (Arc<T>) | Смешанно |

---

## 4. Инициализация и режимы отказа

### Вариант A: LazyLock + first-touch panic

```rust
pub static SETTINGS: LazyLock<Settings> = LazyLock::new(|| {
    Settings::load_from_default_path()
        .expect("FATAL: cannot load config.json")
});
```

**Хороший сценарий:** main() в第一个 вызове `SETTINGS.workspace.root` загружает конфиг за 0.5ms. Всё работает.

**Плохой сценарий — отсутствует config.json:**

```
$ iskin
thread 'main' panicked at crates/iskin_config/src/lib.rs:5:10:
FATAL: cannot load config.json: No such file or directory (os error 2)
```

Это приемлемо. Паника при старте, сообщение понятное. Но есть нюанс:

**Плохой сценарий — ошибка глубоко в рантайме:**

```rust
// iskin_core запущен, работает 30 минут, создал 3 reasoning-потока.
// Внезапно вызывается новый код-путь, который впервые обращается к SETTINGS.
// Но SETTINGS уже загружен при старте — этот сценарий невозможен при
// правильной инициализации. LazyLock загружает один раз при первом обращении.
```

**Реальная проблема A:** LazyLock не даёт контролировать *момент* загрузки. Вызов `SETTINGS.workspace.root` в первый раз посреди рантайма запускает чтение файла и парсинг JSON — это IO + CPU в неожиданном месте. Решается принудительной инициализацией в `main()`:

```rust
fn main() {
    LazyLock::force(&iskin_config::SETTINGS);  // Форсируем загрузку здесь
    // Если config.json сломан — падаем сразу, до любой логики
    iskin_core::Core::new().run();
}
```

С `LazyLock::force` проблема контролируемого момента инициализации решена.

### Вариант B: eager load в main

```rust
fn main() {
    let settings = match Settings::load_from_path(&config_path) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("FATAL: cannot load config from {}: {}", config_path, e);
            eprintln!("Expected a JSON file with workspace, layers, and limits sections.");
            eprintln!("Run 'iskin init' to create a default config.");
            std::process::exit(1);
        }
    };
    let settings = Arc::new(settings);
    // ...
}
```

**Преимущества:**
- Ошибка загрузки обрабатывается до создания любого компонента
- Можно вывести help-текст («запусти `iskin init`»)
- Можно предложить интерактивное создание конфига
- `Settings::load` возвращает `Result` с контекстной ошибкой (какой ключ отсутствует, какая строка JSON)

**Недостатки:** никаких. Это буквально чтение файла в main.

### Вариант C: смешанный

```rust
fn main() {
    // 1. Загружаем всё из одного файла
    let raw: RawConfig = RawConfig::load(&config_path)
        .unwrap_or_else(|e| { /* human-friendly error */ });

    // 2. Инициализируем глобальные пути — force LazyLock
    iskin_config::init_paths(raw.workspace);

    // 3. Поведенческие настройки — в Arc для DI
    let layer_settings = Arc::new(raw.layers);
    let limits = Arc::new(raw.limits);

    // 4. Запуск
    let core = iskin_core::Core::new(layer_settings, limits);
    core.run().await;
}
```

**Сводка по инициализации:**

| Критерий | A | B | C |
|---|---|---|---|
| Контроль момента загрузки | ✅ (c LazyLock::force) | ✅ | ✅ |
| Человеко-читаемая ошибка | ⚠️ panic с сообщением | ✅ process::exit с help | ✅ |
| Интерактивное создание конфига | ❌ сложно (panic уже случился) | ✅ легко (Err → wizard) | ✅ |
| Частичная инициализация | ❌ всё или ничего | ✅ можно подставить defaults | ⚠️ пути всё или ничего |

---

## 5. Стоимость бойлерплейта

### Честный подсчёт для варианта B в 10-крейтовом workspace

Смотрим на каждый крейт и считаем дополнительные поля в конструкторах:

| Крейт | Нужны настройки? | Доп. поля в new() | Что именно |
|---|---|---|---|
| `iskin_types` | Только определение структур | 0 | — |
| `iskin_llm` | Да | 1 | `layer_settings: Arc<LayerSettings>` |
| `iskin_memory` | Да (пути, лимиты) | 2 | `data_dir: PathBuf`, `max_facts: usize` |
| `iskin_selector` | Да (лимиты) | 1 | `max_context_facts: usize` |
| `iskin_ingress` | Да (LLM-настройки + лимиты) | 2 | `layer_settings: Arc<LayerSettings>`, `max_tokens: usize` |
| `iskin_recorder` | Да (LLM-настройки) | 1 | `layer_settings: Arc<LayerSettings>` |
| `iskin_env` | Да (пути) | 1 | `workspace_root: PathBuf` |
| `iskin_tools` | Нет | 0 | — |
| `iskin_core` | Да (все настройки) | 2 | `all_layers: Arc<AllLayerSettings>`, `limits: Arc<Limits>` |
| `iskin` (bin) | Только загрузка | 0 (не конструктор) | — |

**Итого: ~10 дополнительных полей в конструкторах на весь workspace.** Из них 6 полей — это `Arc<LayerSettings>` (повторяющийся паттерн), и 4 — скалярные значения (`PathBuf`, `usize`).

**«Церемония» в iskin_core — точка сборки:**

```rust
// iskin_core создаёт ВСЕ компоненты. Здесь виден весь бойлерплейт:
impl Core {
    pub fn new(layers: Arc<AllLayerSettings>, limits: Arc<Limits>) -> Self {
        let llm_ingress   = DeepSeekCaller::new(layers.ingress.clone());
        let llm_core      = DeepSeekCaller::new(layers.core.clone());
        let llm_selector  = DeepSeekCaller::new(layers.selector.clone());
        let llm_recorder  = DeepSeekCaller::new(layers.recorder.clone());
        let llm_monitor   = DeepSeekCaller::new(layers.monitor.clone());

        let memory    = FactStore::new(
            iskin_config::PATHS.memory_dir.clone(),  // из гибрида
            limits.max_context_facts,
        );
        let selector  = ContextAssembler::new(memory.clone(), limits.max_context_facts);
        let ingress   = Ingress::new(llm_ingress, limits.max_response_tokens);
        let recorder  = Recorder::new(llm_recorder, memory.clone());
        let env       = Environment::new(iskin_config::PATHS.workspace_root.clone());
        let tools     = ToolExecutor::new();

        Self {
            ingress, selector, recorder, env, tools,
            llm_core, llm_monitor, memory,
            layers, limits,
        }
    }
}
```

Это ~25 строк конструктора. Не тривиально, но и не катастрофа. В варианте A тот же конструктор был бы:

```rust
impl Core {
    pub fn new() -> Self {
        let llm_ingress   = DeepSeekCaller::new();
        let llm_core      = DeepSeekCaller::new();
        // ... все new() без параметров
    }
}
```

Разница: 2 параметра у `Core::new()` и `Arc::clone()` для каждого подслоя vs 0 параметров. Стоимость — O(N_компонентов) дополнительных строк, но эти строки *документируют* архитектуру: глядя на конструктор Core, видно, какие компоненты с какими настройками созданы.

**Вывод по бойлерплейту:** аргумент «DI добавляет кучу церемонии» преувеличен для workspace из 10 крейтов. Реальная стоимость — ~10 дополнительных полей суммарно, из которых 6 — одинаковый паттерн `Arc<LayerSettings>`. Это не нулевая стоимость, но она окупается тестируемостью и явностью. Для сравнения: в C++ проекте с 50+ классами, передающими `const Config&` через 5 слоёв, боль была бы реальной. Для 10 крейтов Rust с максимум 2 уровнями вложенности — нет.

---

## 6. Rust-специфичная механика

### LazyLock vs once_cell vs lazy_static

| Механизм | Статус | Синтаксис |
|---|---|---|
| `std::sync::LazyLock` | Стабилизирован в Rust 1.80 (июль 2024) | `static X: LazyLock<T> = LazyLock::new(|| ...)` |
| `once_cell::sync::Lazy` | Стабильный крейт, де-факто стандарт до 1.80 | `static X: Lazy<T> = Lazy::new(|| ...)` |
| `lazy_static!` | Макрос, использовался в kajiya | `lazy_static! { static ref X: Mutex<T> = ... }` |

**Что использует kajiya (контекст Никиты):**

```rust
// kajiya использует lazy_static! + Mutex:
lazy_static! {
    static ref SHADER_CACHE: Mutex<ShaderCache> = Mutex::new(ShaderCache::new());
}
```

Mutex там нужен, потому что shader cache *мутирует* (добавляются новые скомпилированные шейдеры). Для иммутабельных настроек Mutex не нужен.

**Почему НЕ нужен Mutex для настроек IskIn:**

```rust
// Настройки никогда не меняются после инициализации.
// LazyLock даёт &T — shared reference, можно читать из любого потока.
// Mutex<T> дал бы &mut T через lock() — избыточно и добавляет contention.
pub static SETTINGS: LazyLock<Settings> = LazyLock::new(|| Settings::load());
// SETTINGS.layers.core.model — это &str, чтение без синхронизации.
```

**Рекомендация:** использовать `std::sync::LazyLock` (std, без внешних крейтов). Проект новый, MSRV можно сразу поставить 1.80+. Никаких `once_cell`/`lazy_static` в зависимостях.

### Сравнение стоимости доступа: LazyLock vs Arc

```rust
// LazyLock::Deref:
// - После инициализации: разыменование указателя на внутренний OnceLock<T>
// - Внутренне: UnsafeCell<T> + AtomicUsize для состояния Once
// - После первого доступа: один pointer deref (~1ns)
// - До инициализации: atomic CAS + вызов замыкания

// Arc::clone + Deref:
// - Arc::clone: atomic increment (lock inc на x86 — ~10ns)
// - Deref: разыменование указателя (~1ns)
// - Итого: ~11ns за передачу + доступ
```

Для иммутабельных настроек разница в производительности незаметна. Оба варианта — доли наносекунды на операцию, которые теряются в шуме LLM API-запроса (500ms–30s). **Perf не является критерием выбора.**

### Размеры и аллокации

```rust
// Settings — одна аллокация при загрузке:
// - 5 × LayerSettings (model: String, thinking: enum, temperature: f64)
// - WorkspacePaths: 3 × PathBuf
// - Limits: 2 × usize
// ~500 bytes на куче, одна аллокация

// Arc<Settings> — одна аллокация (Arc) + одна аллокация (Settings внутри)
// LazyLock<Settings> — одна аллокация (Settings внутри OnceLock)
// В обоих случаях: ~500 bytes, одна аллокация, освобождается при завершении процесса
```

### Что будет, если настройки станут мутабельными в будущем

Сейчас — иммутабельно на время жизни процесса. Допустим, через 6 месяцев появится требование: «пользователь меняет модель через веб-интерфейс во время сессии». Как мигрировать?

**Из варианта A:** `static SETTINGS: LazyLock<Mutex<Settings>>` → нужно обернуть в Mutex. Каждый доступ требует `.lock().unwrap()`. Все точки использования меняются. Но главная проблема: `iskin_llm` больше не может держать `&str` на model_name — lifetime под локом.

**Из варианта B:** заменить `Arc<Settings>` на `Arc<RwLock<Settings>>` в main. Все конструкторы принимают `Arc<RwLock<Settings>>` вместо `Arc<Settings>`. Точки использования меняют `settings.model` на `settings.read().unwrap().model`. Но структура зависимостей не меняется — все изменения локализованы в точке использования, а не в точке объявления.

**Из варианта C:** пути остаются `LazyLock<WorkspacePaths>` (им, скорее всего, мутабельность не понадобится). Поведенческие настройки мигрируют аналогично B.

**Вывод по мутабельности:** вариант B существенно легче мигрировать на мутабельные настройки, потому что зависимости уже явные и контролируемые.

---

## 7. Рекомендация

### Рекомендуемый вариант: C (гибрид)

**Что где лежит:**

```
iskin_types/src/config.rs
├── struct WorkspacePaths     — workspace_root, memory_path, prompts_dir
├── struct LayerSettings      — model, thinking, temperature для одного слоя
├── struct AllLayerSettings   — ingress, selector, core, recorder, monitor
└── struct Limits             — max_context_facts, max_response_tokens

iskin_config/src/lib.rs
├── static PATHS: LazyLock<WorkspacePaths>  — глобальный доступ к путям
└── fn init_paths(WorkspacePaths)           — forced init из main

iskin/src/main.rs
├── загрузка RawConfig из JSON
├── валидация (P16, P17)
├── iskin_config::init_paths(raw.workspace)
└── Core::new(Arc::new(raw.layers), Arc::new(raw.limits))
```

### Почему не A (чистый синглтон)

1. **Параллельные потоки.** Архитектура L5–L6 явно требует, чтобы разные reasoning-потоки и мониторы могли использовать разные модели. Глобальный синглтон `SETTINGS.layers.core` не позволяет Stream 3 использовать `deepseek-flash` для дешёвой разведки, пока Stream 1 использует `deepseek-v4-pro` для основного рассуждения.

2. **Тестирование LLM-форматирования.** Проверка, что `iskin_llm` правильно форматирует запросы при разных temperature/model, требует подстановки разных `LayerSettings` — невозможно с глобальным синглтоном без env var гонок.

3. **Нарушение P7 (CFM).** `use iskin_config::SETTINGS` в теле функции — невидимая зависимость. LLM, читающий функцию, не видит в сигнатуре, что она зависит от конфигурации.

### Почему не B (чистый DI)

1. **Пути — настоящая инфраструктура.** `workspace_root` действительно одинаков для всех компонентов и всех потоков. Передавать `PathBuf` через 5 конструкторов ради значения, которое *никогда* не варьируется — чистый бойлерплейт без выгоды. `iskin_env` не станет тестируемее от того, что `workspace_root` приходит через конструктор (тесты всё равно используют `tempfile::TempDir`).

2. **Прагматизм.** Никита знаком с синглтонами из kajiya. Полный отказ от них в пользу DI — идеологическое решение, а не инженерное. Гибрид сохраняет удобство синглтона для того, что действительно глобально (пути), и даёт гибкость DI для того, что варьируется (per-layer LLM).

### Почему C: разделение по оси «варьируется / не варьируется»

| Категория | Варьируется между потоками? | Варьируется в тестах? | Стратегия |
|---|---|---|---|
| `workspace_root` | Нет | Да (tempdir) | Глобальный LazyLock + env var override для тестов |
| `memory_path` | Нет | Да (tempdir) | Глобальный LazyLock + env var override |
| `prompts_dir` | Нет | Да (tempdir) | Глобальный LazyLock + env var override |
| `layer.*.model` | Да (разведка vs основное vs монитор) | Да (разные модели в тестах) | Arc<LayerSettings> DI |
| `layer.*.temperature` | Да | Да | Arc<LayerSettings> DI |
| `layer.*.thinking` | Да | Да | Arc<LayerSettings> DI |
| `max_context_facts` | Нет | Да (граничные условия) | Arc<Limits> DI |
| `max_response_tokens` | Нет | Да (граничные условия) | Arc<Limits> DI |

Граница проходит чётко: что завязано на LLM-роль и может различаться между потоками → DI. Что является инфраструктурой процесса → глобальный LazyLock.

### Code sketch: iskin_config (глобальные пути)

```rust
// crates/iskin_config/Cargo.toml
// [dependencies]
// iskin_types = { path = "../iskin_types" }

// crates/iskin_config/src/lib.rs
use std::sync::LazyLock;
use iskin_types::config::WorkspacePaths;

static WORKSPACE_PATHS: LazyLock<WorkspacePaths> = LazyLock::new(|| {
    // Аварийный default на случай, если init_paths не вызван.
    // В production main() всегда вызывает init_paths до создания компонентов.
    WorkspacePaths::default()
});

/// Вызывается один раз в main() при старте.
/// Паникует, если пути уже инициализированы (ошибка программиста).
pub fn init_paths(paths: WorkspacePaths) {
    // LazyLock можно инициализировать ровно один раз.
    // Если main() не вызвал init_paths, используется default (выше).
    // Для гарантии можно использовать std::sync::OnceLock напрямую,
    // но LazyLock + force проще.
    let _ = LazyLock::force(&WORKSPACE_PATHS);
    // В реальном коде — set paths через внутреннюю мутабельность
    // или использовать OnceLock напрямую вместо LazyLock.
}

/// Доступ к путям из любого крейта.
pub fn paths() -> &'static WorkspacePaths {
    &WORKSPACE_PATHS
}
```

### Code sketch: iskin_types::config (структуры)

```rust
// crates/iskin_types/src/config.rs

/// Пути рабочего пространства — не варьируются между потоками.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct WorkspacePaths {
    pub workspace_root: std::path::PathBuf,
    pub memory_dir: std::path::PathBuf,
    pub prompts_dir: std::path::PathBuf,
}

impl Default for WorkspacePaths {
    fn default() -> Self {
        let root = dirs::data_dir()
            .unwrap_or_else(|| std::path::PathBuf::from("."))
            .join("iskin");
        Self {
            memory_dir: root.join("memory"),
            prompts_dir: root.join("prompts"),
            workspace_root: root,
        }
    }
}

/// Уровень «размышлений» (thinking) для DeepSeek API.
#[derive(Debug, Clone, Copy, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThinkingLevel {
    Off,
    Auto,
    High,
}

/// LLM-настройки для одного слоя (роли).
/// ВАрьируются между разными reasoning-потоками.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct LayerSettings {
    pub model: String,
    pub thinking: ThinkingLevel,
    pub temperature: f64,
}

/// Все per-layer LLM-настройки, загруженные из конфига.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct AllLayerSettings {
    pub ingress: LayerSettings,
    pub selector: LayerSettings,
    pub core: LayerSettings,
    pub recorder: LayerSettings,
    pub monitor: LayerSettings,
}

/// Лимиты системы.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct Limits {
    pub max_context_facts: usize,
    pub max_response_tokens: usize,
}

/// Сырой десериализованный конфиг (до валидации).
#[derive(Debug, serde::Deserialize)]
pub struct RawConfig {
    pub workspace: WorkspacePaths,
    pub layers: AllLayerSettings,
    pub limits: Limits,
}

impl RawConfig {
    /// Загрузить из JSON. Возвращает Err с человекопонятным сообщением.
    pub fn load(path: &std::path::Path) -> Result<Self, ConfigError> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| ConfigError::Read(path.to_path_buf(), e))?;
        let raw: Self = serde_json::from_str(&text)
            .map_err(|e| ConfigError::Parse(e))?;
        raw.validate()?;
        Ok(raw)
    }

    fn validate(&self) -> Result<(), ConfigError> {
        // P16 (Never Trust Input): проверяем инварианты
        if self.layers.core.temperature < 0.0 || self.layers.core.temperature > 2.0 {
            return Err(ConfigError::InvalidValue(
                "layers.core.temperature must be in [0.0, 2.0]".into()
            ));
        }
        // ... остальные проверки
        Ok(())
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("cannot read config file {0}: {1}")]
    Read(std::path::PathBuf, std::io::Error),
    #[error("invalid JSON in config: {0}")]
    Parse(serde_json::Error),
    #[error("invalid config value: {0}")]
    InvalidValue(String),
}
```

### Code sketch: iskin_core (сборка с DI)

```rust
// crates/iskin_core/src/lib.rs
use std::sync::Arc;
use iskin_types::config::{AllLayerSettings, Limits};

pub struct Core {
    ingress: Ingress,
    selector: ContextAssembler,
    recorder: Recorder,
    env: Environment,
    tools: ToolExecutor,
    core_llm: DeepSeekCaller,
    monitor_llm: DeepSeekCaller,
    memory: FactStore,
}

impl Core {
    pub fn new(
        layers: Arc<AllLayerSettings>,
        limits: Arc<Limits>,
    ) -> Self {
        let core_llm    = DeepSeekCaller::new(layers.core.clone());
        let monitor_llm = DeepSeekCaller::new(layers.monitor.clone());
        let ingress_llm = DeepSeekCaller::new(layers.ingress.clone());
        let recorder_llm = DeepSeekCaller::new(layers.recorder.clone());

        let memory   = FactStore::new(
            iskin_config::paths().memory_dir.clone(),
            limits.max_context_facts,
        );
        let selector = ContextAssembler::new(
            memory.clone(),
            limits.max_context_facts,
        );
        let ingress  = Ingress::new(
            ingress_llm,
            limits.max_response_tokens,
        );
        let recorder = Recorder::new(
            recorder_llm,
            memory.clone(),
        );
        let env      = Environment::new(
            iskin_config::paths().workspace_root.clone(),
        );
        let tools    = ToolExecutor::new();
        // tools не нужны настройки — он только исполняет действия

        Self {
            ingress, selector, recorder, env, tools,
            core_llm, monitor_llm, memory,
        }
    }

    /// Создать reasoning-поток с кастомными настройками (разведка, быстрая модель).
    pub fn spawn_explorer_stream(
        &self,
        goal: Goal,
        context: Vec<Fact>,
        explorer_settings: Arc<LayerSettings>,
    ) -> ReasoningStream {
        let explorer_llm = DeepSeekCaller::new(explorer_settings);
        ReasoningStream::new(goal, context, explorer_llm, self.memory.clone())
    }
}
```

### Code sketch: iskin_llm (получает настройки явно)

```rust
// crates/iskin_llm/src/lib.rs
use std::sync::Arc;
use iskin_types::config::LayerSettings;

pub struct DeepSeekCaller {
    settings: Arc<LayerSettings>,
    client: reqwest::Client,
}

impl DeepSeekCaller {
    pub fn new(settings: Arc<LayerSettings>) -> Self {
        Self {
            settings,
            client: reqwest::Client::new(),
        }
    }

    pub async fn call(&self, prompt: &str) -> Result<String, LlmError> {
        let body = serde_json::json!({
            "model": self.settings.model,
            "temperature": self.settings.temperature,
            "messages": [{"role": "user", "content": prompt}],
        });
        // ... HTTP-запрос к DeepSeek API
        todo!()
    }
}
```

### Миграция на мутабельные настройки (если потребуется)

```rust
// Шаг 1: заменить Arc<AllLayerSettings> на Arc<RwLock<AllLayerSettings>>
// в iskin/src/main.rs:
let layers = Arc::new(RwLock::new(raw.layers));

// Шаг 2: обновить сигнатуру Core::new:
pub fn new(layers: Arc<RwLock<AllLayerSettings>>, limits: Arc<Limits>) -> Self { ... }

// Шаг 3: iskin_llm теперь принимает Arc<RwLock<LayerSettings>>
// или, лучше, подписывается на изменения через watch-канал tokio:
pub struct DeepSeekCaller {
    settings_rx: watch::Receiver<LayerSettings>,  // получает обновления
}
// Это позволяет менять модель на лету без RwLock и без пересоздания компонентов.
```

---

## 8. Сравнительная таблица (все критерии)

| Критерий | A: Синглтон | B: Чистый DI | C: Гибрид (рекомендация) |
|---|---|---|---|
| **Параллельные потоки** | ❌ одна модель на слой | ✅ per-stream настройки | ✅ per-stream настройки |
| **Тестирование LLM-настроек** | ❌ env var + serial | ✅ прямая подстановка | ✅ прямая подстановка |
| **Тестирование путей** | ⚠️ env var override | ✅ прямая подстановка | ⚠️ env var override |
| **Параллельные тесты** | ✅ (только чтение) | ✅ (изоляция) | Смешанно |
| **Явность зависимостей (P7)** | ❌ скрытая | ✅ в сигнатурах | ✅ для LLM / ⚠️ для путей |
| **Модульность (P22)** | ⚠️ скрытая связность | ✅ границы прозрачны | Смешанно |
| **Бойлерплейт** | Минимальный | ~10 полей / ~25 строк | ~6 полей / ~20 строк |
| **Инициализация** | LazyLock + force | Eager в main | Смешанно |
| **Человеко-читаемая ошибка** | ⚠️ panic | ✅ process::exit + help | ✅ |
| **Миграция на мутабельность** | ❌ требует Mutex везде | ⚠️ замена Arc на RwLock | ⚠️ замена Arc на RwLock для слоёв |
| **Знакомость (kajiya)** | ✅ похоже на lazy_static | ❌ непохоже | ⚠️ частично похоже |
| **Зависимости крейтов** | iskin_config добавляется всем | Без доп. крейта | iskin_config для путей |
| **Perf (доступ к значению)** | ~1ns (deref) | ~11ns (Arc::clone+deref) | Смешанно |

---

## 9. Проект записи в журнал решений

### D5 — Стратегия конфигурации: гибрид (глобальные пути + DI для LLM-настроек) (2026-07-16, на рассмотрении)

**Decision:** настройки конфигурации разделены на две категории с разными стратегиями доступа:

1. **Инфраструктурные пути** (`workspace_root`, `memory_dir`, `prompts_dir`) — глобальный `LazyLock<WorkspacePaths>` в крейте `iskin_config`. Инициализируются принудительно в `main()` до создания любых компонентов. Доступ через `iskin_config::paths()`.

2. **Per-layer LLM-настройки** (`model`, `thinking`, `temperature` для ingress/selector/core/recorder/monitor) — `Arc<LayerSettings>`, передаваемые через конструкторы (dependency injection). `AllLayerSettings` и `Limits` загружаются в `main()` и передаются в `iskin_core::Core::new()`.

**Структуры конфигурации** определены в `iskin_types::config` (W1: используются >1 крейтом): `WorkspacePaths`, `LayerSettings`, `AllLayerSettings`, `Limits`, `RawConfig`, `ConfigError`.

**Rationale:**
- **Параллельные потоки (L5–L6):** архитектура требует, чтобы разные reasoning-потоки могли использовать разные модели (дорогую для основного рассуждения, дешёвую для разведки, минимальную для мониторов). Глобальный синглтон даёт одно значение на слой — этого недостаточно. DI позволяет `iskin_core` создавать `DeepSeekCaller` с произвольными `LayerSettings` для каждого потока.
- **Пути — настоящая инфраструктура:** `workspace_root` не варьируется ни между потоками, ни между слоями. Передача через 5+ конструкторов — чистый бойлерплейт без инженерной выгоды. Глобальный `LazyLock` с forced init в `main()` даёт удобство без потери контроля над ошибками.
- **Тестирование:** per-layer LLM-настройки должны подставляться в тестах (разные temperature/model для проверки форматирования промптов). Глобальный синглтон потребовал бы env var + `#[serial]`, что ломает параллелизм тестов. DI решает это естественно — тест создаёт `Arc::new(LayerSettings { ... })` и передаёт в конструктор.
- **CFM (P7):** явная передача `Arc<LayerSettings>` в конструктор делает зависимость видимой в сигнатуре. `LazyLock<WorkspacePaths>` для путей — приемлемый компромисс (пути нужны везде и никогда не меняются; скрывать эту зависимость в сигнатуре каждой функции — избыточно).
- **Fail-fast (P17):** загрузка и валидация конфига происходят в `main()` до создания компонентов. При ошибке — `process::exit(1)` с человекопонятным сообщением и подсказкой (`iskin init`).

**Consequence:**
- Появляется крейт `iskin_config` (зависит только от `iskin_types`), содержащий глобальный `LazyLock<WorkspacePaths>`.
- `iskin_memory`, `iskin_env` и `iskin_selector` зависят от `iskin_config` для доступа к путям.
- `iskin_llm` НЕ зависит от `iskin_config` — он получает `Arc<LayerSettings>` через конструктор.
- `iskin_core::Core::new()` принимает 2 параметра: `Arc<AllLayerSettings>` и `Arc<Limits>`. Внутри конструктора ~25 строк распределяют настройки по компонентам.
- При переходе на мутабельные настройки (если потребуется) — LLM-часть мигрирует на `Arc<RwLock<LayerSettings>>` или `tokio::watch`, инфраструктурная часть остаётся без изменений.

**Механика:**
- Используется `std::sync::LazyLock` (Rust 1.80+, без внешних крейтов). Mutex не нужен — настройки иммутабельны после инициализации.
- Загрузка: `serde_json` из JSON-файла. Валидация (P16): проверка границ temperature [0.0, 2.0], непустых model name, существования директорий.

---

## Приложение: альтернативы, рассмотренные и отклонённые

### Полный глобальный синглтон (вариант A)

Отклонён по трём причинам:
1. Не поддерживает per-stream вариацию LLM-настроек (конфликт с L5–L6).
2. Тестирование LLM-форматирования требует env var + serial test (P20: тесты должны быть изолированными).
3. Скрытая зависимость нарушает P7 (CFM) — LLM, читающий код, не видит зависимость от конфигурации в сигнатурах функций.

### Чистый DI с передачей даже путей (вариант B)

Не выбран, потому что:
1. Пути действительно глобальны и не варьируются — бойлерплейт без выгоды.
2. Никита знаком с паттерном синглтона из kajiya — полный отказ был бы идеологическим, а не инженерным решением.
3. Итоговая стоимость DI для путей: +4 поля `PathBuf` в конструкторах, которые всегда содержат одно и то же значение из конфига. Неоправданно.

### Env-переменные вместо файла конфигурации

Отклонено: 10+ параметров (5 слоёв × 3 LLM-настройки + 3 пути + 2 лимита = 20 полей). Env-переменные для такого количества — нечитаемо. JSON-файл — единый источник правды, легко редактируется, поддерживает комментарии (через `serde_json` с `#` в ключах или JSONC).
