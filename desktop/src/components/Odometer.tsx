// Rolling digits, like the site's live counters.
export function Odometer({ value }: { value: string }) {
  return (
    <span className="odo num" aria-label={value}>
      {value.split("").map((ch, i) => {
        const digit = ch >= "0" && ch <= "9" ? Number(ch) : null;
        if (digit === null) return <span key={i}>{ch}</span>;
        return (
          <span key={i} className="odo-col" style={{ transform: `translateY(-${digit}em)` }} aria-hidden>
            {"0123456789".split("").map((d) => (
              <span key={d}>{d}</span>
            ))}
          </span>
        );
      })}
    </span>
  );
}
