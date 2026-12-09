using System.Text.Json;
using System.Text.Json.Serialization;

namespace Irisqo.Client;

/// <summary>The one wire format of irisqo: snake_case, absent fields left out (docs/json-v1.md).</summary>
public static class IrisqoJson
{
    public static readonly JsonSerializerOptions Options = new(JsonSerializerDefaults.Web)
    {
        PropertyNamingPolicy = JsonNamingPolicy.SnakeCaseLower,
        DefaultIgnoreCondition = JsonIgnoreCondition.WhenWritingNull,
        Converters = { new JsonStringEnumConverter(JsonNamingPolicy.SnakeCaseLower, allowIntegerValues: false) },
    };
}

/// <summary>A job as <c>POST /api/v1/jobs</c> and <c>irisqo.enqueue_v1</c> take it: a request to <see cref="Url"/>.
/// Without <see cref="Retry"/> it is not retried.</summary>
public sealed record IrisqoJob(string Url)
{
    /// <summary>A <c>POST</c> to <paramref name="url"/> without a body; <c>POST</c> is the method irisqo takes when none is set.</summary>
    public static IrisqoJob Post(string url) => new(url);

    /// <summary>A <c>POST</c> of <paramref name="body"/> as JSON, the way the endpoint reads it (web defaults: camelCase).</summary>
    public static IrisqoJob Post<T>(string url, T body, JsonSerializerOptions? options = null) =>
        new(url) { Body = Json(body, options) };

    public static IrisqoJob Get(string url) => new(url) { Method = "GET" };

    public static IrisqoJob Put(string url) => new(url) { Method = "PUT" };

    /// <summary>A <c>PUT</c> of <paramref name="body"/> as JSON (web defaults: camelCase).</summary>
    public static IrisqoJob Put<T>(string url, T body, JsonSerializerOptions? options = null) =>
        new(url) { Method = "PUT", Body = Json(body, options) };

    public static IrisqoJob Delete(string url) => new(url) { Method = "DELETE" };

    private static JsonElement Json<T>(T body, JsonSerializerOptions? options) =>
        JsonSerializer.SerializeToElement(body, options ?? JsonSerializerOptions.Web);

    public string? Method { get; init; }
    public Dictionary<string, string>? Headers { get; init; }
    public JsonElement? Body { get; init; }
    public string? Key { get; init; }
    public DateTimeOffset? At { get; init; }
    /// <summary>Seconds from now.</summary>
    public int? Delay { get; init; }
    public IrisqoRetry? Retry { get; init; }
    /// <summary>Milliseconds.</summary>
    public int? Timeout { get; init; }
    public string? FlowKey { get; init; }
    public int? Priority { get; init; }
    public IrisqoCallback? Callback { get; init; }
}

/// <summary>Each method returns a new job or schedule. Keep the result to apply the change.</summary>
public static class IrisqoJobExtensions
{
    public static IrisqoJob Method(this IrisqoJob job, string method) => job with { Method = method };
    public static IrisqoJob Header(this IrisqoJob job, string name, string value) =>
        job with { Headers = new Dictionary<string, string>(job.Headers ?? [], StringComparer.OrdinalIgnoreCase) { [name] = value } };
    /// <summary>A repeated key returns the job that has it: the same work is not queued twice.</summary>
    public static IrisqoJob Key(this IrisqoJob job, string key) => job with { Key = key };
    public static IrisqoJob Delay(this IrisqoJob job, TimeSpan delay) => job with { Delay = (int)Math.Ceiling(delay.TotalSeconds), At = null };
    public static IrisqoJob At(this IrisqoJob job, DateTimeOffset at) => job with { At = at, Delay = null };
    public static IrisqoJob Retry(this IrisqoJob job, IrisqoRetry retry) => job with { Retry = retry };
    /// <summary>How long irisqo waits for the answer: 3 s without it, at most <c>--max-timeout</c>.</summary>
    public static IrisqoJob Timeout(this IrisqoJob job, TimeSpan timeout) => job with { Timeout = (int)timeout.TotalMilliseconds };
    public static IrisqoJob FlowKey(this IrisqoJob job, string flowKey) => job with { FlowKey = flowKey };
    public static IrisqoJob Priority(this IrisqoJob job, int priority) => job with { Priority = priority };
    public static IrisqoJob Callback(this IrisqoJob job, IrisqoCallback callback) => job with { Callback = callback };

    /// <summary>Repeats the job by a cron rule: 5 fields (<c>minute hour day month weekday</c>), or 6 with seconds
    /// first; <c>"0 6 * * *"</c> is 6:00 daily. Declared with <c>AddIrisqoSchedule</c>.</summary>
    public static IrisqoSchedule Cron(this IrisqoJob job, string expression)
    {
        ArgumentException.ThrowIfNullOrWhiteSpace(expression); // a rule missing from the options fails here, not in irisqo
        return new(Scheduled(job)) { Cron = expression };
    }

    /// <summary>Repeats the job every <paramref name="interval"/>, whole seconds, from the first declaration: an
    /// unchanged one at the next start keeps the time of the waiting run.</summary>
    public static IrisqoSchedule Interval(this IrisqoJob job, TimeSpan interval)
    {
        if (interval < TimeSpan.FromSeconds(1) || interval.Ticks % TimeSpan.TicksPerSecond != 0)
            throw new ArgumentOutOfRangeException(nameof(interval), interval, "An interval is whole seconds, at least one.");
        return new(Scheduled(job)) { Interval = (int)interval.TotalSeconds };
    }

    // the key of a schedule is its id, given where it is declared
    private static IrisqoJob Scheduled(IrisqoJob job) => job.Key is null ? job
        : throw new InvalidOperationException("A schedule takes no Key: its id is the key.");
}

/// <summary>Seconds in <see cref="Delay"/> and <see cref="MaxDelay"/>.</summary>
public sealed record IrisqoRetry(IrisqoRetryPolicy Policy, int Count, int? Delay = null, int? MaxDelay = null)
{
    public static IrisqoRetry Fixed(int count, int delay = 0) => new(IrisqoRetryPolicy.Fixed, count, delay);
    public static IrisqoRetry Fibonacci(int count, int delay, int? maxDelay = null) =>
        new(IrisqoRetryPolicy.Fibonacci, count, delay, maxDelay);
    public static IrisqoRetry Exponential(int count, int delay, int? maxDelay = null) =>
        new(IrisqoRetryPolicy.Exponential, count, delay, maxDelay);
}

public enum IrisqoRetryPolicy { Fixed, Fibonacci, Exponential }

/// <summary><c>relay</c> sends the response of the job on as the request; <c>webhook</c> reports the outcome.</summary>
public sealed record IrisqoCallback(string Url)
{
    /// <summary>On success, the response of the job is sent to <paramref name="url"/> as the request.</summary>
    public static IrisqoCallback Relay(string url) => new(url) { Mode = IrisqoCallbackMode.Relay };

    /// <summary>On every outcome (completed, failed, cancelled) a Standard Webhooks event is sent to <paramref name="url"/>.</summary>
    public static IrisqoCallback Webhook(string url) => new(url) { Mode = IrisqoCallbackMode.Webhook };

    public IrisqoCallbackMode? Mode { get; init; }
    public string? Method { get; init; }
    public Dictionary<string, string>? Headers { get; init; }
    /// <summary>The outcomes that make a callback; absent: all three for a webhook, completed for a relay.</summary>
    public IrisqoCallbackType[]? Types { get; init; }
    public IrisqoRetry? Retry { get; init; }
    public int? Timeout { get; init; }
    public string? FlowKey { get; init; }
}

public enum IrisqoCallbackMode { Webhook, Relay }

/// <summary>How a job ended, as the <c>type</c> of a webhook.</summary>
public enum IrisqoCallbackType
{
    [JsonStringEnumMemberName("irisqo.job.completed")] Completed,
    [JsonStringEnumMemberName("irisqo.job.failed")] Failed,
    [JsonStringEnumMemberName("irisqo.job.cancelled")] Cancelled,
}

/// <summary>What irisqo answers to a queued job; <see cref="Id"/> is also <c>Irisqo-Job-Id</c> of the delivery.</summary>
public sealed record JobRef(long Id, string? Key, string? ScheduleId);
