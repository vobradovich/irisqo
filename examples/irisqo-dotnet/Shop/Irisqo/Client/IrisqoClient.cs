using System.Net;
using System.Net.Http.Headers;

namespace Irisqo.Client;

/// <summary>
/// The HTTP API of irisqo (docs/openapi.yaml): the calls a service needs, nothing else. Its retries are those of
/// the standard resilience handler, for the requests that are safe to send twice (<see cref="IsRepeatable"/>).
/// </summary>
public sealed class IrisqoClient(HttpClient http)
{
    private static readonly HttpRequestOptionsKey<bool> Repeatable = new("irisqo.repeatable");
    /// <summary>The attempt of a stored result: the answer is the target's, not irisqo's.</summary>
    internal const string AttemptHeader = "irisqo-attempt";

    /// <summary>Queues a job. A repeated key returns the job that already has it.</summary>
    public async Task<JobRef> EnqueueAsync(IrisqoJob job, CancellationToken ct = default)
    {
        using var request = new HttpRequestMessage(HttpMethod.Post, "api/v1/jobs") { Content = JsonContent.Create(job, options: IrisqoJson.Options) };
        request.Options.Set(Repeatable, job.Key is not null);
        using var response = await http.SendAsync(request, ct);
        return await ReadAsync(response, ct);
    }

    /// <summary>
    /// What a retry may send again: <c>GET</c>, <c>PUT</c>, <c>DELETE</c>, and the <c>POST</c> of a job with a key
    /// (it returns the job of the lost answer). Not a cancel: its second answer, 409, would hide the first.
    /// </summary>
    public static bool IsRepeatable(HttpRequestMessage? request) =>
        request is not null && (request.Method != HttpMethod.Post || request.Options.TryGetValue(Repeatable, out var repeatable) && repeatable);

    /// <summary>Declares the schedule <paramref name="id"/>. The same declaration again changes nothing (the last run);
    /// a changed one replaces the waiting run, unless the schedule is paused.</summary>
    public async Task<JobRef> DeclareScheduleAsync(string id, IrisqoSchedule schedule, CancellationToken ct = default)
    {
        using var response = await http.PutAsJsonAsync($"api/v1/schedules/{Uri.EscapeDataString(id)}", schedule.ToJson(), ct);
        return await ReadAsync(response, ct);
    }

    /// <summary>Deletes a schedule; done also when there is no such schedule.</summary>
    public Task DeleteScheduleAsync(string id, CancellationToken ct = default) =>
        SendAsync(HttpMethod.Delete, $"api/v1/schedules/{Uri.EscapeDataString(id)}", ct, HttpStatusCode.NotFound);

    /// <summary>The job, in whatever state it is; null when irisqo does not have it (never made, or deleted by retention).</summary>
    public async Task<JobRef?> GetJobAsync(long jobId, CancellationToken ct = default)
    {
        using var response = await http.GetAsync($"api/v1/jobs/{jobId}", ct);
        return response.StatusCode == HttpStatusCode.NotFound ? null : await ReadAsync(response, ct);
    }

    /// <summary>Cancels a job that waits. False when the job is running, done or not there: irisqo cancels no running job.</summary>
    public Task<bool> CancelAsync(long jobId, CancellationToken ct = default) =>
        SendAsync(HttpMethod.Post, $"api/v1/jobs/{jobId}/cancel", ct, HttpStatusCode.Conflict, HttpStatusCode.NotFound);

    /// <summary>
    /// The response of the target to the last attempt (<c>GET /api/v1/jobs/{id}/result/raw</c>), the body as a
    /// stream; null while there is none. Dispose it.
    /// </summary>
    public async Task<IrisqoRawResult?> GetResultRawAsync(long jobId, CancellationToken ct = default)
    {
        var response = await http.GetAsync($"api/v1/jobs/{jobId}/result/raw", HttpCompletionOption.ResponseHeadersRead, ct);
        try
        {
            // a result always has its attempt: a 404 without it is irisqo's, no result yet; any other status is the target's
            if (!response.Headers.TryGetValues(AttemptHeader, out var attempt))
            {
                if (response.StatusCode == HttpStatusCode.NotFound)
                {
                    response.Dispose();
                    return null;
                }
                await EnsureSuccessAsync(response, ct);
                throw new HttpRequestException("irisqo answered without irisqo-attempt.", null, response.StatusCode);
            }
            if (!int.TryParse(attempt.First(), out var number))
                throw new HttpRequestException($"irisqo answered irisqo-attempt: {attempt.First()}.", null, response.StatusCode);
            return new IrisqoRawResult(response, number, await response.Content.ReadAsStreamAsync(ct));
        }
        catch
        {
            response.Dispose();
            throw;
        }
    }

    private async Task<bool> SendAsync(HttpMethod method, string path, CancellationToken ct, params HttpStatusCode[] refused)
    {
        using var request = new HttpRequestMessage(method, path);
        using var response = await http.SendAsync(request, ct);
        if (refused.Contains(response.StatusCode))
            return false;
        await EnsureSuccessAsync(response, ct);
        return true;
    }

    private static async Task<JobRef> ReadAsync(HttpResponseMessage response, CancellationToken ct)
    {
        await EnsureSuccessAsync(response, ct);
        return (await response.Content.ReadFromJsonAsync<JobRef>(IrisqoJson.Options, ct))!;
    }

    private static async Task EnsureSuccessAsync(HttpResponseMessage response, CancellationToken ct)
    {
        if (response.IsSuccessStatusCode)
            return;
        // problem+json (RFC 9457): the detail and the errors named by field say what to change
        var problem = await response.Content.ReadAsStringAsync(ct);
        throw new HttpRequestException($"irisqo answered {(int)response.StatusCode}: {problem}", null, response.StatusCode);
    }
}

/// <summary>
/// The response of the target as irisqo keeps it, as NSwag's <c>FileResponse</c>; <see cref="Status"/> is
/// <c>204</c> also when the attempt got no HTTP response.
/// </summary>
public sealed class IrisqoRawResult(HttpResponseMessage response, int attempt, Stream body) : IDisposable, IAsyncDisposable
{
    public HttpStatusCode Status => response.StatusCode;
    /// <summary>The attempt that got this response, from 0.</summary>
    public int Attempt { get; } = attempt;
    /// <summary>The <c>content-*</c> headers of the target: its type, length, encoding.</summary>
    public HttpContentHeaders Headers => response.Content.Headers;
    public Stream Body { get; } = body;

    public void Dispose()
    {
        Body.Dispose();
        response.Dispose();
    }

    public async ValueTask DisposeAsync()
    {
        await Body.DisposeAsync();
        response.Dispose();
    }
}
