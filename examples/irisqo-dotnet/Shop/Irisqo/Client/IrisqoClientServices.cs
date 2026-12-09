using System.Net.Http.Headers;
using Microsoft.Extensions.Http.Resilience;
using Microsoft.Extensions.Options;
using Polly;

namespace Irisqo.Client;

/// <summary>The API of irisqo: <c>BaseUrl</c> and <c>ApiToken</c> of the <c>Irisqo</c> section.</summary>
public sealed class IrisqoClientOptions
{
    /// <summary>The API of irisqo, <c>http://irisqo:8102</c>: for the client, not for the outbox.</summary>
    public string? BaseUrl { get; set; }

    /// <summary>The bearer token of irisqo (<c>--api-token</c>).</summary>
    public string? ApiToken { get; set; }
}

public static class IrisqoClientServiceExtensions
{
    /// <summary><see cref="IrisqoClient"/> with the standard resilience handler, options from <paramref name="section"/>.</summary>
    public static IHttpClientBuilder AddIrisqoClient(this IServiceCollection services, IConfiguration section)
    {
        services.AddOptions<IrisqoClientOptions>()
            .Bind(section)
            .Validate(o => Uri.TryCreate(o.BaseUrl, UriKind.Absolute, out _), "Irisqo:BaseUrl is not an absolute URL.")
            .ValidateOnStart();

        var client = services.AddHttpClient<IrisqoClient>((sp, http) =>
        {
            var options = sp.GetRequiredService<IOptions<IrisqoClientOptions>>().Value;
            http.BaseAddress = new Uri(options.BaseUrl!.TrimEnd('/') + "/");
            if (options.ApiToken is { Length: > 0 } token)
                http.DefaultRequestHeaders.Authorization = new AuthenticationHeaderValue("Bearer", token);
        });
        client.AddStandardResilienceHandler(o =>
        {
            // every call is bounded, retries included: a frozen irisqo must not hang a request of the service
            o.AttemptTimeout.Timeout = TimeSpan.FromSeconds(5);
            o.TotalRequestTimeout.Timeout = TimeSpan.FromSeconds(15);
            // a POST of a job is repeated only with a key: then irisqo returns the job of the lost answer (IsRepeatable)
            o.Retry.ShouldHandle = args => ValueTask.FromResult(
                IsIrisqoFailure(args.Outcome) && IrisqoClient.IsRepeatable(args.Context.GetRequestMessage()));
            o.CircuitBreaker.ShouldHandle = args => ValueTask.FromResult(IsIrisqoFailure(args.Outcome));
        });
        return client;
    }

    // a 5xx of a stored result (result/raw) is the target's answer, not a failure of irisqo: no retry, no open circuit
    internal static bool IsIrisqoFailure(Outcome<HttpResponseMessage> outcome) =>
        HttpClientResiliencePredicates.IsTransient(outcome) && outcome.Result?.Headers.Contains(IrisqoClient.AttemptHeader) != true;
}
