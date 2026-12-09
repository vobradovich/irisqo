using System.Security.Claims;
using System.Text.Encodings.Web;
using Microsoft.AspNetCore.Authentication;
using Microsoft.Extensions.Options;

namespace Irisqo.AspNetCore;

/// <summary>The keys of the <c>Irisqo</c> section that check a delivery: <c>SigningKeys</c>, <c>AllowUnsigned</c>.</summary>
public sealed class IrisqoAuthenticationOptions : AuthenticationSchemeOptions
{
    /// <summary><c>whsec_…</c> keys, as in <c>--signing-key</c>; several for a rotation.</summary>
    public string[] SigningKeys { get; set; } = [];

    /// <summary>For development only: take deliveries without a signature.</summary>
    public bool AllowUnsigned { get; set; }

    internal IReadOnlyList<byte[]> Keys => field ??= SigningKeys.Select(IrisqoSignature.ParseKey).ToArray();

    public override void Validate()
    {
        if (!AllowUnsigned && SigningKeys.Length == 0)
            throw new InvalidOperationException("Irisqo:SigningKeys is empty: set a key, or Irisqo:AllowUnsigned for development.");
        _ = Keys; // a malformed key stops the start, not the first delivery
    }
}

public static class IrisqoAuthenticationExtensions
{
    public const string Scheme = "Irisqo";

    /// <summary>The claim of the id of the delivery: <c>Irisqo-Job-Id</c>, or <c>webhook-id</c> of a webhook.</summary>
    public const string DeliveryIdClaim = "irisqo_delivery_id";

    /// <summary>The scheme <c>Irisqo</c>: a delivery signed by irisqo, options from <paramref name="section"/>.</summary>
    public static AuthenticationBuilder AddIrisqo(this AuthenticationBuilder builder, IConfiguration section)
    {
        builder.Services.AddOptions<IrisqoAuthenticationOptions>(Scheme).ValidateOnStart();
        return builder.AddScheme<IrisqoAuthenticationOptions, IrisqoAuthenticationHandler>(Scheme, section.Bind);
    }

    /// <summary>The endpoint (or every endpoint of the group) takes signed deliveries of irisqo only: 401 otherwise.</summary>
    public static TBuilder RequireIrisqo<TBuilder>(this TBuilder builder) where TBuilder : IEndpointConventionBuilder =>
        builder.RequireAuthorization(policy => policy.AddAuthenticationSchemes(Scheme).RequireClaim(DeliveryIdClaim));

    /// <summary>The id of the delivery, the same on every attempt; null on a request not authenticated by irisqo.</summary>
    // from the identity of the scheme only: another scheme (a JWT) may carry a claim of the same name
    public static string? IrisqoDeliveryId(this ClaimsPrincipal user) =>
        user.Identities.FirstOrDefault(i => i.AuthenticationType == Scheme)?.FindFirst(DeliveryIdClaim)?.Value;
}

/// <summary>
/// Checks the signature of a delivery (docs/callbacks.md#signature) over the body as sent, read before the
/// endpoint binds it and rewound.
/// </summary>
internal sealed class IrisqoAuthenticationHandler(IOptionsMonitor<IrisqoAuthenticationOptions> options, ILoggerFactory logger,
    UrlEncoder encoder) : AuthenticationHandler<IrisqoAuthenticationOptions>(options, logger, encoder)
{
    private const int MaxBody = 1 << 20;

    protected override async Task<AuthenticateResult> HandleAuthenticateAsync()
    {
        // the Standard Webhooks names for a webhook, the Irisqo-* ones for a job and a relay
        var headers = Request.Headers;
        var webhook = headers.ContainsKey("webhook-id");
        string? id = webhook ? headers["webhook-id"] : headers["Irisqo-Job-Id"];
        if (string.IsNullOrEmpty(id))
            return AuthenticateResult.NoResult();

        if (!Options.AllowUnsigned)
        {
            // the limit of the buffer: past it the read throws
            Request.EnableBuffering(MaxBody, MaxBody);
            using var body = new MemoryStream();
            try
            {
                await Request.Body.CopyToAsync(body, Context.RequestAborted);
            }
            catch (IOException)
            {
                return AuthenticateResult.Fail("The body is too large.");
            }
            Request.Body.Position = 0;
            var (timestamp, signature) = webhook
                ? (headers["webhook-timestamp"], headers["webhook-signature"])
                : (headers["Irisqo-Timestamp"], headers["Irisqo-Signature"]);
            if (!IrisqoSignature.Verify(Options.Keys, id, timestamp, signature,
                    body.GetBuffer().AsSpan(0, (int)body.Length), TimeProvider.GetUtcNow()))
                return AuthenticateResult.Fail("The delivery is not signed by irisqo.");
        }
        // the id is the same on every attempt
        var user = new ClaimsPrincipal(new ClaimsIdentity([new Claim(IrisqoAuthenticationExtensions.DeliveryIdClaim, id)], Scheme.Name));
        return AuthenticateResult.Success(new AuthenticationTicket(user, Scheme.Name));
    }
}

